use std::{
    collections::VecDeque,
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use midi::{Channel, Message, ToRawMessages};
use midir::{MidiOutput, MidiOutputConnection, MidiOutputPort};
use num::FromPrimitive;

use crate::{
    data::{
        commands::{CommandKind, MidiCommand, PlaybackAction},
        config::TITLE,
        instrument::Patch,
        metronome::{Metronome, MetronomeMode},
        midi::{
            DEFAULT_BPM, DEFAULT_SPEED, MIDI_CHANNEL_MAX, MidiEvent, PULSES_PER_QUARTER,
            VELOCITY_MAX, pulse_duration, raw_message_to_bytes, scale_velocity,
        },
        note::{Note, NoteKind},
        pattern::{Pattern, PatternId},
        project::{Project, SequenceRow},
    },
    engine::{
        command_handler::{
            CommandContext, MidiCommandHandler, NoteAction, PlaybackCommandHandler, RowFlow,
            SlideTarget, retrig_velocity,
        },
        effects::{MidiEffectChain, Timing, create_chain},
        handle::{ClockSource, EngineCommand, EngineStatus},
        notes::MIDI_CHANNEL_COUNT,
        voices::Voices,
    },
    tui::constants::MAX_TRACKS,
};

/// How long a metronome click lasts, a 1/16.
const CLICK_PULSES: u32 = PULSES_PER_QUARTER / 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum PlayMode {
    Paused,
    Song,
    Pattern,
    Block,
}
impl PlayMode {
    /// Converts the stored atomic value back into a mode.
    pub fn from_u8(value: u8) -> Self {
        return match value {
            1 => PlayMode::Song,
            2 => PlayMode::Pattern,
            3 => PlayMode::Block,
            _ => PlayMode::Paused,
        };
    }
}

#[derive(Clone, Copy)]
struct Position {
    sequence_index: usize,
    repeat: u8,
    pattern: PatternId,
    row: usize,
}

struct Clock {
    /// Whether pulses come from the clock input rather than the engine's own timer.
    follows_input: bool,
    next_pulse: Instant,
    /// Each pulse is a tick of the row, which ends after the speed's worth of them.
    tick: u32,
}

/// The shortest wait for a pulse before a silent clock input counts as stopped.
const CLOCK_DROPOUT_MIN: Duration = Duration::from_millis(500);

/// What the clock input asked for, waiting on its next pulse.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingTransport {
    Start,
    Continue,
}

/// Something a track does later in the current row.
#[derive(Clone, Copy)]
struct ScheduledNote {
    tick: u32,
    kind: Scheduled,
}

#[derive(Clone, Copy)]
enum Scheduled {
    /// Plays the note once, from a delay.
    Once(Note),
    /// Replays the note every `every` ticks, like FT2's multi retrig.
    Retrig {
        note: Note,
        every: u32,
        volume: u8,
        fixed: Option<u8>,
    },
    /// Replays the note every `every` ticks until the row ends, without changing it.
    Repeat { note: Note, every: u32 },
    /// Releases the track's note.
    Cut,
}

/// A note from the next row that starts before its row, gliding from the track's current
/// note when `legato`. It keeps the mutes of the pattern it belongs to.
#[derive(Clone, Copy)]
struct EarlyNote {
    tick: u32,
    note: Note,
    legato: bool,
    mutes: [bool; 16],
}

pub struct MtrakEngine {
    commands: Receiver<EngineCommand>,
    events: Sender<MidiEvent>,
    status: Arc<EngineStatus>,

    patterns: Vec<Arc<Pattern>>,
    sequence: Vec<SequenceRow>,
    bpm: u8,
    speed: u8,
    /// The song's own, before G and H change it.
    global_velocity: u8,
    row_delay: u8,
    stop_after_row: bool,
    send_midi_clock: bool,
    metronome: Metronome,
    recording: bool,
    click_release: Option<(u32, Vec<Message>)>,
    output_connection: Option<MidiOutputConnection>,
    pending_events: Vec<MidiEvent>,
    mode: PlayMode,
    position: Position,
    block: (usize, usize),
    clock: Option<Clock>,
    clock_source: ClockSource,
    /// Where the clock input's Continue picks up in the song, kept when playback stops.
    resume: Option<(Position, u32)>,
    pending_transport: Option<PendingTransport>,
    /// Where the next row plays from after a pattern switch or sequence jump.
    pending_jump: Option<Position>,
    /// Timestamps of the clock input's last beat of pulses, oldest first.
    external_pulses: VecDeque<u64>,
    /// The average time between pulses from the clock input over the last beat.
    external_period: Duration,
    /// When the last pulse from the clock input arrived.
    last_external_pulse_at: Option<Instant>,
    voices: Voices,
    scheduled_notes: [Option<ScheduledNote>; MAX_TRACKS as usize],
    early_notes: [Option<EarlyNote>; MAX_TRACKS as usize],
    /// The next row's notes that were already started early, per track.
    started_early: [Option<Note>; MAX_TRACKS as usize],
    /// The last note each track played, which a retrig without a note of its own repeats.
    last_notes: [Option<Note>; MAX_TRACKS as usize],
    /// Ticks since each track's last note, like FT2's retrig counter.
    retrig_counters: [u32; MAX_TRACKS as usize],
    /// Each track's last retrig interval and velocity change, like FT2's effect memory.
    retrig_memory: [(u8, u8); MAX_TRACKS as usize],
    /// Cells of the next row whose note was just recorded live, and already heard.
    recorded_ahead: Vec<(PatternId, usize, usize)>,
    /// Ticks since the row started, counting on through a delayed row's repeats.
    row_tick: u32,

    midi_command_handler: MidiCommandHandler,
    playback_command_handler: PlaybackCommandHandler,
    /// Pulses since the current pattern's first row, for effects' timing.
    pattern_pulse: u32,
    /// Each instrument's live effects. The UI sends a whole chain when a project loads, and
    /// changes it in place after that.
    effect_chains: [MidiEffectChain; MIDI_CHANNEL_COUNT],
    /// Sent when one changes, when the output connects and when playback starts.
    patches: [Patch; MIDI_CHANNEL_COUNT],
}

impl MtrakEngine {
    pub fn new(
        commands: Receiver<EngineCommand>,
        events: Sender<MidiEvent>,
        status: Arc<EngineStatus>,
    ) -> Self {
        return Self {
            commands,
            events,
            status,
            patterns: Vec::new(),
            sequence: Vec::new(),
            bpm: DEFAULT_BPM,
            speed: DEFAULT_SPEED,
            global_velocity: u8::MAX,
            row_delay: 0,
            stop_after_row: false,
            send_midi_clock: false,
            metronome: Metronome::new(),
            recording: false,
            click_release: None,
            output_connection: None,
            mode: PlayMode::Paused,
            block: (0, 0),
            position: Position {
                sequence_index: 0,
                repeat: 0,
                pattern: PatternId(0),
                row: 0,
            },
            pending_events: vec![],
            clock: None,
            clock_source: ClockSource::Internal,
            resume: None,
            pending_transport: None,
            pending_jump: None,
            external_pulses: VecDeque::with_capacity(PULSES_PER_QUARTER as usize + 1),
            external_period: pulse_duration(DEFAULT_BPM),
            last_external_pulse_at: None,
            voices: Voices::new(),
            scheduled_notes: [None; MAX_TRACKS as usize],
            early_notes: [None; MAX_TRACKS as usize],
            started_early: [None; MAX_TRACKS as usize],
            last_notes: [None; MAX_TRACKS as usize],
            retrig_counters: [0; MAX_TRACKS as usize],
            retrig_memory: [(0, 0); MAX_TRACKS as usize],
            recorded_ahead: Vec::new(),
            row_tick: 0,

            midi_command_handler: MidiCommandHandler::new(),
            playback_command_handler: PlaybackCommandHandler::new(),
            pattern_pulse: 0,
            effect_chains: std::array::from_fn(|_| MidiEffectChain::new()),
            patches: [Patch::default(); MIDI_CHANNEL_COUNT],
        };
    }

    /// Main loop: waits for commands until the next clock deadline, then advances the clock.
    pub fn run(mut self) {
        loop {
            let received = match self.next_deadline() {
                Some(deadline) => self
                    .commands
                    .recv_timeout(deadline.saturating_duration_since(Instant::now())),
                None => self
                    .commands
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(command) => self.apply(command),
                Err(RecvTimeoutError::Timeout) => self.advance_clock(),
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.dispatch_pending();
        }
    }

    /// Handles one command sent from the UI.
    fn apply(&mut self, command: EngineCommand) {
        match command {
            EngineCommand::SetOutputPort(port) => self.connect_out(port),
            EngineCommand::PlayPattern(id) => self.play_pattern(id),
            EngineCommand::PlaySong(sequence_index) => self.play_song(sequence_index),
            EngineCommand::PlayBlock {
                pattern,
                first_row,
                last_row,
            } => self.play_block(pattern, first_row, last_row),
            EngineCommand::EndBlockLoop => self.end_block_loop(),
            EngineCommand::SkipRecordedNote {
                pattern,
                row,
                track,
            } => {
                let ahead = self
                    .clock
                    .as_ref()
                    .is_some_and(|clock| clock.tick * 2 >= self.ticks_per_line() as u32);
                if ahead {
                    self.recorded_ahead.push((pattern, row, track));
                }
            }
            EngineCommand::Panic => self.panic(),
            EngineCommand::SwitchPattern(id) => self.switch_pattern(id),
            EngineCommand::JumpToSequence(sequence_index) => self.jump_to_sequence(sequence_index),
            EngineCommand::Stop => self.stop(),
            EngineCommand::SetPattern(id, pattern) => self.set_pattern(id, pattern),
            EngineCommand::SetSequence(sequence) => self.sequence = sequence,
            EngineCommand::SetBpm(bpm) => self.bpm = bpm,
            EngineCommand::SetSpeed(speed) => self.speed = speed,
            EngineCommand::Event(message) => self.pending_events.push(message),
            EngineCommand::PlayNote {
                track,
                channel,
                pitch,
                velocity,
            } => {
                let mut out = vec![];
                self.voices
                    .note_on(track, channel, pitch, velocity, &mut out);
                self.dispatch_messages(out);
            }
            EngineCommand::ReleaseNote(track) => {
                let mut out = vec![];
                self.voices.release(track, &mut out);
                self.dispatch_messages(out);
            }
            EngineCommand::ReleasePitch { track, pitch } => {
                let mut out = vec![];
                self.voices.release_pitch(track, pitch, &mut out);
                self.dispatch_messages(out);
            }
            EngineCommand::SetGlobalVolume { channel, volume } => {
                self.voices.set_global_volume(channel as usize, volume)
            }
            EngineCommand::SetGlobalVelocity(velocity) => {
                self.global_velocity = velocity;
                self.sync_global_velocity();
            }
            EngineCommand::SetTranspose(transpose) => self.voices.set_transpose(transpose),
            EngineCommand::SetChannelTranspose { channel, transpose } => self
                .voices
                .set_channel_transpose(channel as usize, transpose),
            EngineCommand::SetDefaultCC { channel, control } => self
                .midi_command_handler
                .set_default_control(channel as usize, control),
            EngineCommand::SetBendRange { channel, range } => self
                .midi_command_handler
                .set_bend_range(channel as usize, range),
            EngineCommand::SetPatch { channel, patch } => self.set_patch(channel, patch),
            EngineCommand::SetEffectChain { channel, chain } => {
                self.set_effect_chain(channel as usize, chain)
            }
            EngineCommand::SetEffectParam {
                channel,
                effect,
                param,
                value,
            } => {
                if let Some(chain) = self.effect_chains.get_mut(channel as usize) {
                    chain.set_param(effect, param, value);
                }
            }
            EngineCommand::AddEffect { channel, settings } => {
                if let Some(chain) = self.effect_chains.get_mut(channel as usize) {
                    chain.push_settings(&settings);
                }
            }
            EngineCommand::RemoveEffect { channel, effect } => {
                let mut out = vec![];
                if let Some(chain) = self.effect_chains.get_mut(channel as usize) {
                    chain.remove(effect, &mut out);
                }
                self.output_messages(out);
            }
            EngineCommand::MoveEffect { channel, from, to } => {
                if let Some(chain) = self.effect_chains.get_mut(channel as usize) {
                    chain.move_effect(from, to);
                }
            }
            EngineCommand::SetEffectEnabled {
                channel,
                effect,
                enabled,
            } => {
                let mut out = vec![];
                if let Some(chain) = self.effect_chains.get_mut(channel as usize) {
                    chain.set_enabled(effect, enabled, &mut out);
                }
                self.output_messages(out);
            }
            EngineCommand::SetEffectParamCc {
                channel,
                effect,
                param,
                cc,
            } => {
                if let Some(chain) = self.effect_chains.get_mut(channel as usize) {
                    chain.set_param_cc(effect, param, cc);
                }
            }
            EngineCommand::SetMidiClock(enabled) => self.send_midi_clock = enabled,
            EngineCommand::SetMetronome(metronome) => self.metronome = metronome,
            EngineCommand::SetRecording(recording) => self.recording = recording,
            EngineCommand::SetClockSource(source) => self.set_clock_source(source),
            EngineCommand::ExternalClock(timestamp) => self.external_pulse(timestamp),
            EngineCommand::ExternalStart => self.pending_transport = Some(PendingTransport::Start),
            EngineCommand::ExternalContinue => {
                self.pending_transport = Some(PendingTransport::Continue)
            }
            EngineCommand::ExternalSongPosition(sixteenths) => self.song_position(sixteenths),
            EngineCommand::ExternalStop => {
                self.pending_transport = None;
                if self.clock.as_ref().is_some_and(|clock| clock.follows_input) {
                    self.stop();
                }
            }
        }
    }

    /// Stores the engine's copy of a pattern. If it is the one at the play position, notes on
    /// tracks it no longer has are released and newly muted ones are cut.
    fn set_pattern(&mut self, id: PatternId, pattern: Arc<Pattern>) {
        if id.0 as usize >= self.patterns.len() {
            self.patterns
                .resize_with(id.0 as usize + 1, Default::default);
        }
        let old_track_count = self.patterns[id.0 as usize].track_count;
        let new_track_count = pattern.track_count;
        self.patterns[id.0 as usize] = pattern;
        if id != self.position.pattern {
            return;
        }
        if new_track_count < old_track_count {
            let mut out = vec![];
            for track in new_track_count..old_track_count {
                self.voices.cut(track as usize, &mut out);
            }
            self.dispatch_messages(out);
        }
        if self.clock.is_some() {
            self.release_muted();
        }
    }

    /// The pattern at the current play position.
    fn current_pattern(&self) -> Option<&Pattern> {
        return self
            .patterns
            .get(self.position.pattern.0 as usize)
            .map(Arc::as_ref);
    }

    /// The song's BPM, unless a tempo command has changed it.
    fn bpm(&self) -> u8 {
        return self.playback_command_handler.bpm().unwrap_or(self.bpm);
    }

    /// The song's speed (ticks per row), unless a tempo command has changed it.
    fn ticks_per_line(&self) -> u8 {
        return self
            .playback_command_handler
            .speed()
            .unwrap_or(self.speed)
            .max(1);
    }

    /// The time between pulses, from the BPM or measured from the clock input.
    fn pulse_duration(&self) -> Duration {
        return match self.clock_source {
            ClockSource::Internal => pulse_duration(self.bpm()),
            ClockSource::External => self.external_period,
        };
    }

    fn set_clock_source(&mut self, source: ClockSource) {
        if source == self.clock_source {
            return;
        }
        if self.clock.is_some() {
            self.stop();
        }
        self.clock_source = source;
        self.external_period = pulse_duration(self.bpm);
        self.publish_synced_bpm();
        self.resume = None;
        self.pending_transport = None;
        self.external_pulses.clear();
    }

    /// Plays from `position` on the engine's own timer.
    fn play_from(&mut self, mode: PlayMode, position: Position) {
        self.position = position;
        self.start(mode, Message::Start, false, 0);
    }

    /// Shows the measured tempo, ignoring small jitter.
    fn publish_synced_bpm(&self) {
        let bpm = 60.0 / (self.external_period.as_secs_f64() * PULSES_PER_QUARTER as f64);
        if (bpm - self.status.synced_bpm() as f64).abs() < 0.75 {
            return;
        }
        self.status
            .set_synced_bpm(bpm.round().clamp(1.0, u8::MAX as f64) as u8);
    }

    /// Averages the time between clock input pulses over the last beat.
    fn measure_external_pulse(&mut self, timestamp: u64) {
        if self
            .external_pulses
            .back()
            .is_some_and(|&last| timestamp < last || timestamp - last >= 250_000)
        {
            self.external_pulses.clear();
        }
        if self.external_pulses.len() > PULSES_PER_QUARTER as usize {
            self.external_pulses.pop_front();
        }
        self.external_pulses.push_back(timestamp);
        let (Some(&first), Some(&last)) =
            (self.external_pulses.front(), self.external_pulses.back())
        else {
            return;
        };
        let intervals = self.external_pulses.len() as u32 - 1;
        if intervals == 0 {
            return;
        }
        self.external_period = Duration::from_micros(last - first) / intervals;
        self.publish_synced_bpm();
    }

    /// One pulse from the clock input, starting a pending Start or Continue.
    fn external_pulse(&mut self, timestamp: u64) {
        self.last_external_pulse_at = Some(Instant::now());
        self.measure_external_pulse(timestamp);
        if self.clock_source != ClockSource::External {
            return;
        }
        match self.pending_transport.take() {
            Some(PendingTransport::Start) => return self.start_cued(),
            Some(PendingTransport::Continue) => return self.continue_cued(),
            None => {}
        }
        if !self.clock.as_ref().is_some_and(|clock| clock.follows_input) {
            return;
        }
        if let Some(clock) = &mut self.clock {
            clock.next_pulse = Instant::now();
        }
        self.pulse();
    }

    /// The first row of the song.
    fn song_start(&self) -> Position {
        return Position {
            sequence_index: 0,
            repeat: 0,
            pattern: self
                .sequence
                .first()
                .map_or(PatternId(0), |row| row.pattern_id),
            row: 0,
        };
    }

    /// Plays the song from the top on loop, for the clock input's Start.
    fn start_cued(&mut self) {
        self.position = self.song_start();
        self.start(PlayMode::Song, Message::Start, true, 0);
    }

    /// Picks up where the clock input stopped, or where its song position pointed.
    fn continue_cued(&mut self) {
        let Some((position, tick)) = self.resume.take() else {
            return self.start_cued();
        };
        self.position = position;
        self.start(PlayMode::Song, Message::Continue, true, tick);
    }

    /// Sets where the clock input's Continue picks up, from a song position pointer.
    fn song_position(&mut self, sixteenths: u16) {
        let pulses = sixteenths as usize * (PULSES_PER_QUARTER / 4) as usize;
        self.resume = self.song_position_at(pulses);
    }

    /// The row and tick `pulses` pulses into the song, at the song's speed.
    fn song_position_at(&self, pulses: usize) -> Option<(Position, u32)> {
        let speed = self.speed.max(1) as usize;
        let row_count = |id: PatternId| {
            self.patterns
                .get(id.0 as usize)
                .map_or(0, |p| p.row_count() as usize)
        };
        let total: usize = self
            .sequence
            .iter()
            .map(|row| row_count(row.pattern_id) * row.repeats as usize)
            .sum();
        if total == 0 {
            return None;
        }
        let mut remaining = pulses / speed % total;
        for (sequence_index, sequence_row) in self.sequence.iter().enumerate() {
            let count = row_count(sequence_row.pattern_id);
            for repeat in 0..sequence_row.repeats {
                if remaining < count {
                    let position = Position {
                        sequence_index,
                        repeat,
                        pattern: sequence_row.pattern_id,
                        row: remaining,
                    };
                    return Some((position, (pulses % speed) as u32));
                }
                remaining -= count;
            }
        }
        return None;
    }

    fn play_pattern(&mut self, id: PatternId) {
        let position = Position {
            sequence_index: 0,
            repeat: 0,
            pattern: id,
            row: 0,
        };
        self.play_from(PlayMode::Pattern, position);
    }

    fn play_song(&mut self, sequence_index: usize) {
        let Some(sequence_row) = self.sequence.get(sequence_index) else {
            return;
        };
        let position = Position {
            sequence_index,
            repeat: 0,
            pattern: sequence_row.pattern_id,
            row: 0,
        };
        self.play_from(PlayMode::Song, position);
    }

    fn play_block(&mut self, id: PatternId, first_row: usize, last_row: usize) {
        let rows = self
            .patterns
            .get(id.0 as usize)
            .map_or(0, |p| p.row_count() as usize);
        if rows == 0 {
            return;
        }
        let last_row = last_row.min(rows - 1);
        self.block = (first_row.min(last_row), last_row);
        let position = Position {
            sequence_index: 0,
            repeat: 0,
            pattern: id,
            row: self.block.0,
        };
        self.play_from(PlayMode::Block, position);
    }

    /// Lets the pattern play on past the end of the block, without restarting anything.
    fn end_block_loop(&mut self) {
        if self.mode != PlayMode::Block {
            return;
        }
        self.mode = PlayMode::Pattern;
        self.status.set_play_mode(PlayMode::Pattern);
        self.reschedule_early_notes();
    }

    /// Carries on in pattern `id` from the next row.
    fn switch_pattern(&mut self, id: PatternId) {
        if self.clock.is_none() || self.mode != PlayMode::Pattern {
            return;
        }
        let rows = self
            .patterns
            .get(id.0 as usize)
            .map_or(0, |p| p.row_count() as usize);
        if rows == 0 {
            return;
        }
        self.pending_jump = Some(Position {
            sequence_index: 0,
            repeat: 0,
            pattern: id,
            row: (self.position.row + 1) % rows,
        });
        self.reschedule_early_notes();
        self.status.set_position(
            self.position.sequence_index,
            id.0 as usize,
            self.position.row.min(rows - 1),
        );
    }

    /// Jumps to the start of sequence position `sequence_index` on the next row.
    fn jump_to_sequence(&mut self, sequence_index: usize) {
        if self.clock.is_none() || self.mode != PlayMode::Song {
            return;
        }
        let Some(sequence_row) = self.sequence.get(sequence_index) else {
            return;
        };
        let position = Position {
            sequence_index,
            repeat: 0,
            pattern: sequence_row.pattern_id,
            row: 0,
        };
        self.pending_jump = Some(position);
        self.reschedule_early_notes();
        self.status
            .set_position(sequence_index, position.pattern.0 as usize, 0);
    }

    /// Replans the early notes for the row a jump goes to.
    fn reschedule_early_notes(&mut self) {
        self.early_notes = [None; MAX_TRACKS as usize];
        self.schedule_early_notes();
    }

    /// Resets voices and the clock, then plays the row, starting `tick` into it.
    fn start(&mut self, mode: PlayMode, transport: Message, follows_input: bool, tick: u32) {
        if self.current_pattern().is_none() {
            self.stop();
            return;
        }
        self.pending_jump = None;
        let mut out = vec![];
        self.voices.release_all(&mut out);
        out.extend(self.reset_commands());
        self.dispatch_messages(out);
        self.reset_effects();
        self.send_patches();
        self.pattern_pulse = self.position.row as u32 * self.ticks_per_line() as u32 + tick;
        let now = Instant::now();
        self.clock = Some(Clock {
            follows_input,
            next_pulse: now,
            tick,
        });
        self.mode = mode;
        self.status.set_play_mode(mode);
        self.publish_position();
        self.dispatch(MidiEvent::Message(transport));
        self.send_clock();
        self.tick_effects();
        if tick == 0 {
            self.play_row();
        }
        self.finish_effects();
        self.click_metronome();
        self.publish_quantized_position();
        self.time_next_pulse(now);
    }

    /// Schedules the pulse after `pulse_time`, at the current tempo.
    fn time_next_pulse(&mut self, pulse_time: Instant) {
        let pulse_duration = self.pulse_duration();
        if let Some(clock) = &mut self.clock {
            clock.next_pulse = pulse_time + pulse_duration;
        }
    }

    /// Stops playback and releases every sounding note.
    fn stop(&mut self) {
        self.pending_jump = None;
        // resume on the next tick, so a Continue stays in step with the master
        if let Some(clock) = &self.clock {
            let next_tick = clock.tick + 1;
            self.resume = match self.mode {
                PlayMode::Song if next_tick < self.ticks_per_line() as u32 => {
                    Some((self.position, next_tick))
                }
                PlayMode::Song => self
                    .next_position(&self.position)
                    .map(|position| (position, 0)),
                _ => None,
            };
        }
        self.clock = None;
        self.mode = PlayMode::Paused;
        self.status.set_play_mode(PlayMode::Paused);
        let mut out = vec![Message::Stop];
        out.extend(self.click_release.take().map_or(vec![], |(_, offs)| offs));
        self.voices.release_all(&mut out);
        out.extend(self.reset_commands());
        let mut events: Vec<MidiEvent> = out.into_iter().map(MidiEvent::Message).collect();
        events.push(MidiEvent::NotesOffAll);
        self.dispatch(MidiEvent::Aggregate(events));
        self.reset_effects();
    }

    /// Stops playback and silences and resets every channel.
    fn panic(&mut self) {
        if self.clock.is_some() {
            self.stop();
        }
        let mut out = vec![];
        self.voices.release_all(&mut out);
        out.extend(self.reset_commands());
        for channel in 0..=MIDI_CHANNEL_MAX {
            let channel = Channel::from_u8(channel).unwrap();
            out.push(Message::AllNotesOff(channel));
            out.push(Message::AllSoundOff(channel));
            out.push(Message::ResetAllControllers(channel));
        }
        self.dispatch_messages(out);
        self.reset_effects();
    }

    /// When the engine's own timer next needs to wake up for a pulse.
    fn next_deadline(&self) -> Option<Instant> {
        let clock = self.clock.as_ref()?;
        if clock.follows_input {
            return self.clock_dropout_deadline();
        }
        return Some(clock.next_pulse);
    }

    /// When following the clock input stops, if no pulse arrives before then.
    fn clock_dropout_deadline(&self) -> Option<Instant> {
        let timeout = (self.external_period * PULSES_PER_QUARTER * 2).max(CLOCK_DROPOUT_MIN);
        return Some(self.last_external_pulse_at? + timeout);
    }

    /// Catches up on every pulse that is due by now.
    fn advance_clock(&mut self) {
        let now = Instant::now();
        if self.clock.as_ref().is_some_and(|clock| clock.follows_input)
            && self
                .clock_dropout_deadline()
                .is_some_and(|deadline| deadline <= now)
        {
            self.stop();
            return;
        }
        while self
            .clock
            .as_ref()
            .is_some_and(|clock| !clock.follows_input && clock.next_pulse <= now)
        {
            self.pulse();
        }
    }

    /// One MIDI clock pulse, which is one tick of the row.
    fn pulse(&mut self) {
        if self.current_pattern().is_none() {
            self.stop();
            return;
        }
        let ticks_per_line = self.ticks_per_line();
        let Some(clock) = &mut self.clock else {
            return;
        };
        let pulse_time = clock.next_pulse;
        clock.tick += 1;
        let row_done = clock.tick >= ticks_per_line as u32;
        if row_done {
            clock.tick = 0;
        }
        self.send_clock();
        if row_done && self.stop_after_row {
            self.stop();
            self.resume = None;
            return;
        }
        if row_done && self.row_delay > 0 {
            self.row_delay -= 1;
            self.pattern_pulse += 1;
            if self.row_delay == 0 {
                self.schedule_early_notes();
            }
            self.tick_effects();
            self.command_tick();
        } else if row_done {
            let previous_row = self.position.row;
            self.advance_row();
            if self.clock.is_none() {
                return;
            }
            self.pattern_pulse = match self.position.row {
                0 => 0,
                row if row == previous_row + 1 => self.pattern_pulse + 1,
                row => row as u32 * self.ticks_per_line() as u32,
            };
            self.tick_effects();
            self.play_row();
        } else {
            self.pattern_pulse += 1;
            self.tick_effects();
            self.command_tick();
        }
        self.finish_effects();
        self.click_metronome();
        self.publish_quantized_position();
        self.time_next_pulse(pulse_time);
    }

    /// Beats are counted from the top of the pattern, so the accent always lands on its first row.
    fn click_metronome(&mut self) {
        let mut out = vec![];
        if let Some((pulses, _)) = &mut self.click_release {
            *pulses = pulses.saturating_sub(1);
        }
        if self
            .click_release
            .as_ref()
            .is_some_and(|(pulses, _)| *pulses == 0)
        {
            out.extend(self.click_release.take().map_or(vec![], |(_, offs)| offs));
        }
        let clicks = match self.metronome.mode {
            MetronomeMode::Off => false,
            MetronomeMode::Recording => self.recording,
            MetronomeMode::Always => true,
        };
        if clicks && self.pattern_pulse.is_multiple_of(PULSES_PER_QUARTER) {
            out.extend(self.click_release.take().map_or(vec![], |(_, offs)| offs));
            let beat = self.pattern_pulse / PULSES_PER_QUARTER;
            let metronome = self.metronome;
            let (note, velocity) = match beat % metronome.beats_per_bar.max(1) as u32 {
                0 => (metronome.accent_note, metronome.accent_velocity),
                _ => (metronome.beat_note, metronome.beat_velocity),
            };
            let mut offs = vec![];
            for channel in (0..=MIDI_CHANNEL_MAX).filter(|&c| metronome.sends_to(c)) {
                let channel = Channel::from_u8(channel).unwrap();
                out.push(Message::NoteOn(channel, note, velocity.min(VELOCITY_MAX)));
                offs.push(Message::NoteOff(channel, note, 0));
            }
            self.click_release = Some((CLICK_PULSES, offs));
        }
        self.output_messages(out);
    }

    fn send_clock(&mut self) {
        if self.send_midi_clock {
            self.dispatch(MidiEvent::Message(Message::TimingClock));
        }
    }

    /// Moves the position forward a row, stopping when the song ends.
    fn advance_row(&mut self) {
        let next = self
            .pending_jump
            .take()
            .or_else(|| self.next_position(&self.position));
        match next {
            Some(position) => {
                self.position = position;
                self.publish_position();
            }
            None => {
                self.stop();
                self.resume = None;
            }
        }
    }

    /// `None` only when the pattern it needs is gone.
    fn next_position(&self, position: &Position) -> Option<Position> {
        let mut next = *position;
        if self.mode == PlayMode::Block {
            let (first_row, last_row) = self.block;
            next.row = match next.row {
                row if row >= last_row || row < first_row => first_row,
                row => row + 1,
            };
            return Some(next);
        }
        next.row += 1;
        let row_count = self
            .patterns
            .get(next.pattern.0 as usize)
            .map_or(0, |p| p.row_count() as usize);
        if next.row < row_count {
            return Some(next);
        }
        next.row = 0;
        if self.mode == PlayMode::Pattern {
            return Some(next);
        }

        next.repeat += 1;
        let repeats = self
            .sequence
            .get(next.sequence_index)
            .map_or(0, |row| row.repeats);
        if next.repeat < repeats {
            return Some(next);
        }
        next.repeat = 0;
        next.sequence_index += 1;
        if next.sequence_index >= self.sequence.len() {
            next.sequence_index = 0;
        }
        next.pattern = self.sequence.get(next.sequence_index)?.pattern_id;
        return Some(next);
    }

    /// How many rows one pass through the current play mode covers, to bound lookahead.
    fn rows_per_pass(&self) -> usize {
        let rows = |id: PatternId| {
            self.patterns
                .get(id.0 as usize)
                .map_or(0, |p| p.row_count() as usize)
        };
        match self.mode {
            PlayMode::Pattern => return rows(self.position.pattern),
            PlayMode::Block => return self.block.1 - self.block.0 + 1,
            _ => {}
        }
        return self
            .sequence
            .iter()
            .map(|row| rows(row.pattern_id) * row.repeats as usize)
            .sum();
    }

    /// Finds the next CC or slide command on the track after the current row, and how many
    /// ticks away it is; for slides that send a CC, a SetCC first means there is nothing to reach.
    fn find_slide_target(&self, track: usize, stop_at_set_cc: bool) -> Option<SlideTarget> {
        let mut position = self.position;
        let mut ticks = 0;
        for step in 0..self.rows_per_pass() {
            ticks += self.ticks_per_line() as u32;
            position = match self.pending_jump {
                Some(jump) if step == 0 => jump,
                _ => self.next_position(&position)?,
            };
            let note = self
                .patterns
                .get(position.pattern.0 as usize)?
                .get_event(position.row, track)?;
            match note.command.kind {
                CommandKind::Midi(command) if command.is_slide_target() => {
                    return Some(SlideTarget {
                        value: note.command.value,
                        ticks,
                    });
                }
                CommandKind::Midi(MidiCommand::SetCC) if stop_at_set_cc => return None,
                _ => {}
            }
        }
        return None;
    }

    /// Looks ahead in the song for commands that need it.
    fn command_context(&self, track: usize, command: MidiCommand) -> CommandContext {
        if !command.is_slide() {
            return CommandContext::default();
        }
        return CommandContext {
            slide_target: self.find_slide_target(track, command.slides_cc()),
        };
    }

    /// Clears command state so nothing carries over between playbacks, and returns the
    /// messages that undo what commands left set on the synth. These go out even on muted
    /// channels, like the all sound off on stop, so a synth is never left bent.
    fn reset_commands(&mut self) -> Vec<Message> {
        self.scheduled_notes = [None; MAX_TRACKS as usize];
        self.early_notes = [None; MAX_TRACKS as usize];
        self.started_early = [None; MAX_TRACKS as usize];
        self.last_notes = [None; MAX_TRACKS as usize];
        self.retrig_counters = [0; MAX_TRACKS as usize];
        self.retrig_memory = [(0, 0); MAX_TRACKS as usize];
        self.recorded_ahead.clear();
        self.row_delay = 0;
        self.row_tick = 0;
        self.stop_after_row = false;
        let mut events = vec![];
        self.midi_command_handler.reset(&mut events);
        self.playback_command_handler.reset();
        self.sync_global_velocity();
        return events
            .into_iter()
            .flat_map(MidiEvent::into_messages)
            .collect();
    }

    /// Advances running commands by one tick and returns their messages.
    fn tick_commands(&mut self) -> Vec<MidiEvent> {
        let mut events = vec![];
        self.midi_command_handler.tick(&mut events, self.row_tick);
        return events;
    }

    /// The channel mutes of the pattern being played.
    fn current_mutes(&self) -> [bool; 16] {
        return self
            .current_pattern()
            .map_or([false; 16], |pattern| pattern.channel_mutes);
    }

    /// Live recording writes here: this row for the first half of it, the next row after that.
    fn publish_quantized_position(&self) {
        let Some(clock) = &self.clock else {
            return;
        };
        let position = match clock.tick * 2 < self.ticks_per_line() as u32 {
            true => Some(self.position),
            false => self
                .pending_jump
                .or_else(|| self.next_position(&self.position)),
        };
        let Some(position) = position else {
            return;
        };
        self.status
            .set_record_position(position.pattern.0 as usize, position.row);
    }

    /// Shares the play position with the UI.
    fn publish_position(&self) {
        self.status.set_position(
            self.position.sequence_index,
            self.position.pattern.0 as usize,
            self.position.row,
        );
    }

    /// Runs each track's command for the row at the current position, then sends its note.
    /// Commands come first so a CC lands before the note starts and a velocity slide can set
    /// the note's velocity. They run on muted channels too so their effects stay in step;
    /// only their output is dropped.
    fn play_row(&mut self) {
        self.row_tick = 0;
        let row_tick = self.tick_commands();
        let mutes = self.current_mutes();
        let Some(pattern) = self.patterns.get(self.position.pattern.0 as usize) else {
            return;
        };
        let Some(row) = pattern.rows.get(self.position.row) else {
            return;
        };
        let tracks = row.tracks.clone();
        self.playback_command_handler
            .start_row(self.position.pattern.0 as usize, self.position.row);
        let mut out = vec![];
        self.voices.release_channels(&mutes, &mut out);
        self.voices.tick(&mut out);
        out.extend(audible(row_tick, &mutes));
        // notes still waiting were scheduled past the end of the row, so they never play
        self.scheduled_notes = [None; MAX_TRACKS as usize];
        self.early_notes = [None; MAX_TRACKS as usize];
        let started_early = std::mem::take(&mut self.started_early);
        let here = (self.position.pattern, self.position.row);
        let recorded_ahead: Vec<usize> = std::mem::take(&mut self.recorded_ahead)
            .into_iter()
            .filter(|&(pattern, row, _)| (pattern, row) == here)
            .map(|(_, _, track)| track)
            .collect();
        for (track, note) in tracks.iter().enumerate() {
            let mut bends_to_note = false;
            if let Some(pitch) = note.command.pitch_action() {
                let mut events = vec![];
                bends_to_note =
                    self.midi_command_handler
                        .pitch_command(&mut events, track, pitch, note);
                out.extend(audible(events, &mutes));
            }
            let action = match note.command.kind {
                CommandKind::None => NoteAction::Play,
                CommandKind::Midi(command) => {
                    let context = self.command_context(track, command);
                    let mut events = vec![];
                    self.midi_command_handler.handle_command(
                        &mut events,
                        track,
                        command,
                        note,
                        &context,
                    );
                    out.extend(audible(events, &mutes));
                    NoteAction::Play
                }
                CommandKind::Playback(command) => self
                    .playback_command_handler
                    .apply(track, command.decode(note.command.value)),
            };
            match action {
                _ if bends_to_note => {}
                // the row before already started this note
                _ if started_early[track] == Some(*note) => {}
                _ if recorded_ahead.contains(&track) => {}
                NoteAction::Play => self.play_note(track, note, None, &mutes, &mut out),
                NoteAction::Legato(overlap) => {
                    self.play_note(track, note, Some(overlap), &mutes, &mut out)
                }
                NoteAction::Skip => {}
                NoteAction::RetrigNote(every) => {
                    // like FT2's E9x, without a note it repeats the track's last one
                    let repeated = match note.kind {
                        NoteKind::Empty => self.last_notes[track],
                        _ => {
                            self.play_note(track, note, None, &mutes, &mut out);
                            Some(*note)
                        }
                    };
                    match repeated {
                        Some(last) if every == 0 && matches!(note.kind, NoteKind::Empty) => {
                            self.play_note(track, &last, None, &mutes, &mut out)
                        }
                        Some(repeated) if every > 0 => {
                            self.scheduled_notes[track] = Some(ScheduledNote {
                                tick: every as u32,
                                kind: Scheduled::Repeat {
                                    note: repeated,
                                    every: every as u32,
                                },
                            });
                        }
                        _ => {}
                    }
                }
                NoteAction::Cut(0) => self.voices.cut(track, &mut out),
                NoteAction::Cut(tick) => {
                    self.play_note(track, note, None, &mutes, &mut out);
                    self.scheduled_notes[track] = Some(ScheduledNote {
                        tick: tick as u32,
                        kind: Scheduled::Cut,
                    });
                }
                NoteAction::Delay(tick) => {
                    self.scheduled_notes[track] = Some(ScheduledNote {
                        tick: tick as u32,
                        kind: Scheduled::Once(*note),
                    });
                }
                NoteAction::Retrig { every, volume } => {
                    let memory = &mut self.retrig_memory[track];
                    if every != 0 {
                        memory.0 = every;
                    }
                    if volume != 0 {
                        memory.1 = volume;
                    }
                    let (every, volume) = *memory;
                    // like FT2, a retrig without a note repeats the track's last one
                    let retriggered = match note.kind {
                        NoteKind::Empty => self.last_notes[track],
                        _ => {
                            self.play_note(track, note, None, &mutes, &mut out);
                            Some(*note)
                        }
                    };
                    if let Some(retriggered) = retriggered {
                        self.scheduled_notes[track] = Some(ScheduledNote {
                            tick: 0,
                            kind: Scheduled::Retrig {
                                note: retriggered,
                                every: every as u32,
                                volume,
                                fixed: note.velocity,
                            },
                        });
                        // FT2 counts the row start too, unless the row sets a volume
                        if note.velocity.is_none() {
                            self.count_retrig_tick(track, &mutes, &mut out);
                        }
                    }
                }
            }
        }
        let flow = self.playback_command_handler.take_flow();
        self.apply_flow(flow);
        self.sync_global_velocity();
        // a delayed row plans the next row's early notes on its last pass instead
        if self.row_delay == 0 {
            self.schedule_early_notes();
        }
        self.dispatch_messages(out);
    }

    fn apply_flow(&mut self, flow: RowFlow) {
        self.stop_after_row = flow.stop;
        self.row_delay = flow.delay;
        if let Some(target) = self.flow_target(flow) {
            self.pending_jump = Some(target);
        }
    }

    /// FT2's E6y, B and D, in that order. Playing a single pattern, a break stays inside it; a
    /// block loop ignores all three.
    fn flow_target(&self, flow: RowFlow) -> Option<Position> {
        let row_count = |id: PatternId| {
            self.patterns
                .get(id.0 as usize)
                .map_or(0, |p| p.row_count() as usize)
        };
        // same as FT2: breaking past the end just starts the pattern over
        let break_row = |target: &mut Position| {
            if let Some(row) = flow.break_row {
                let row = row as usize;
                target.row = if row < row_count(target.pattern) {
                    row
                } else {
                    0
                };
            }
        };
        if let Some(row) = flow.loop_row
            && self.mode != PlayMode::Block
        {
            return Some(Position {
                row,
                ..self.position
            });
        }
        return match self.mode {
            PlayMode::Pattern => {
                flow.break_row?;
                let mut target = self.position;
                break_row(&mut target);
                Some(target)
            }
            PlayMode::Song if flow.jump.is_some() || flow.break_row.is_some() => {
                let mut target = match flow.jump {
                    Some(index) => {
                        let index = match (index as usize) < self.sequence.len() {
                            true => index as usize,
                            false => 0,
                        };
                        Position {
                            sequence_index: index,
                            repeat: 0,
                            pattern: self.sequence.get(index)?.pattern_id,
                            row: 0,
                        }
                    }
                    None => {
                        let last_row = row_count(self.position.pattern).saturating_sub(1);
                        let end = Position {
                            row: last_row,
                            ..self.position
                        };
                        self.next_position(&end)?
                    }
                };
                break_row(&mut target);
                Some(target)
            }
            _ => None,
        };
    }

    fn sync_global_velocity(&mut self) {
        let velocity = self
            .playback_command_handler
            .global_velocity()
            .unwrap_or(self.global_velocity);
        self.voices.set_global_velocity(velocity);
    }

    /// Sends a cell's note, or releases the track's note for a note off. With `legato`, the
    /// note glides from the track's current one, which keeps sounding that many more ticks.
    fn play_note(
        &mut self,
        track: usize,
        note: &Note,
        legato: Option<u8>,
        mutes: &[bool; 16],
        out: &mut Vec<Message>,
    ) {
        match note.kind {
            NoteKind::Empty => {}
            NoteKind::Off => self.voices.release(track, out),
            NoteKind::On(pitch) => {
                self.last_notes[track] = Some(*note);
                self.retrig_counters[track] = 0;
                let channel = note.instrument_id.unwrap_or(0).min(MIDI_CHANNEL_MAX);
                let track_velocity = self.playback_command_handler.track_velocity(track);
                let velocity = velocity(note.velocity, self.midi_command_handler.velocity(track))
                    .map(|velocity| scale_velocity(velocity, track_velocity, u8::MAX))
                    .filter(|&velocity| velocity > 0);
                let mut events = vec![];
                self.midi_command_handler
                    .note_started(&mut events, track, channel, pitch.0);
                out.extend(audible(events, mutes));
                match velocity {
                    Some(velocity) if !mutes[channel as usize] => match legato {
                        Some(overlap) => self
                            .voices
                            .legato_on(track, channel, pitch.0, velocity, overlap, out),
                        None => {
                            self.voices.note_on(track, channel, pitch.0, velocity, out);
                            let (intervals, strum) = note.command.chord();
                            let chord: Vec<u8> = intervals
                                .into_iter()
                                .map(|interval| pitch.0.saturating_add(interval))
                                .collect();
                            self.voices
                                .chord_on(track, channel, &chord, velocity, strum, out);
                        }
                    },
                    _ => self.voices.release(track, out),
                }
            }
        }
    }

    /// The velocity the cell's note plays at right now, 0 when it's silent.
    fn note_velocity(&self, track: usize, note: &Note) -> u8 {
        return velocity(note.velocity, self.midi_command_handler.velocity(track)).unwrap_or(0);
    }

    /// Looks at the next row for notes that start early, and schedules them into the end of
    /// this row.
    fn schedule_early_notes(&mut self) {
        let ticks = self.ticks_per_line() as u32;
        let Some(next) = self
            .pending_jump
            .or_else(|| self.next_position(&self.position))
        else {
            return;
        };
        let Some(pattern) = self.patterns.get(next.pattern.0 as usize) else {
            return;
        };
        let Some(row) = pattern.rows.get(next.row) else {
            return;
        };
        for (track, note) in row.tracks.iter().enumerate() {
            let CommandKind::Playback(command) = note.command.kind else {
                continue;
            };
            let (early, legato) = match command.decode(note.command.value) {
                PlaybackAction::LegatoEarly(early) => (early, true),
                PlaybackAction::DelayEarly(early) => (early, false),
                _ => continue,
            };
            // tick 0 is this row's own note, so the earliest start is tick 1
            let tick = ticks.saturating_sub(early as u32).max(1);
            if early == 0 || tick >= ticks {
                continue;
            }
            self.early_notes[track] = Some(EarlyNote {
                tick,
                note: *note,
                legato,
                mutes: pattern.channel_mutes,
            });
        }
    }

    /// Plays the scheduled and early notes that are due on the current tick.
    fn play_scheduled_notes(&mut self, mutes: &[bool; 16], out: &mut Vec<Message>) {
        let Some(tick) = self.clock.as_ref().map(|clock| clock.tick) else {
            return;
        };
        for track in 0..self.scheduled_notes.len() {
            let Some(early) = self.early_notes[track].filter(|early| early.tick == tick) else {
                self.play_scheduled_note(track, tick, mutes, out);
                continue;
            };
            // the next row's note takes over the track, so the rest of this row's plans go
            self.early_notes[track] = None;
            self.scheduled_notes[track] = None;
            self.started_early[track] = Some(early.note);
            let legato = early.legato.then_some(0);
            self.play_note(track, &early.note, legato, &early.mutes, out);
        }
    }

    /// Runs the track's delayed note, retrig hit or cut if it is due on `tick`.
    fn play_scheduled_note(
        &mut self,
        track: usize,
        tick: u32,
        mutes: &[bool; 16],
        out: &mut Vec<Message>,
    ) {
        let Some(scheduled) = self.scheduled_notes[track] else {
            return;
        };
        if let Scheduled::Retrig { .. } = scheduled.kind {
            self.count_retrig_tick(track, mutes, out);
            return;
        }
        if scheduled.tick != tick {
            return;
        }
        self.scheduled_notes[track] = None;
        match scheduled.kind {
            Scheduled::Once(note) => self.play_note(track, &note, None, mutes, out),
            Scheduled::Repeat { note, every } => {
                self.scheduled_notes[track] = Some(ScheduledNote {
                    tick: tick + every,
                    kind: Scheduled::Repeat { note, every },
                });
                self.play_note(track, &note, None, mutes, out);
            }
            Scheduled::Retrig { .. } => {}
            Scheduled::Cut => self.voices.cut(track, out),
        }
    }

    /// Counts a tick towards the track's retrig, replaying its note once the interval is up.
    fn count_retrig_tick(&mut self, track: usize, mutes: &[bool; 16], out: &mut Vec<Message>) {
        let Some(ScheduledNote {
            kind:
                Scheduled::Retrig {
                    mut note,
                    every,
                    volume,
                    fixed,
                },
            ..
        }) = self.scheduled_notes[track]
        else {
            return;
        };
        // as in FT2, an interval of 0 repeats on every tick
        let count = self.retrig_counters[track] + 1;
        if count < every {
            self.retrig_counters[track] = count;
            return;
        }
        // as in FT2 the row's volume wins; 0 and 8 leave a velocity slide in charge
        if fixed.is_some() {
            note.velocity = fixed;
        } else if !matches!(volume, 0x0 | 0x8) {
            let previous = self.note_velocity(track, &note);
            note.velocity = Some(retrig_velocity(previous, volume));
        }
        self.scheduled_notes[track] = Some(ScheduledNote {
            tick: 0,
            kind: Scheduled::Retrig {
                note,
                every,
                volume,
                fixed,
            },
        });
        self.play_note(track, &note, None, mutes, out);
    }

    /// Cuts notes on channels muted in the current pattern.
    fn release_muted(&mut self) {
        let Some(pattern) = self.patterns.get(self.position.pattern.0 as usize) else {
            return;
        };
        let mut out = vec![];
        self.voices
            .release_channels(&pattern.channel_mutes, &mut out);
        self.dispatch_messages(out);
    }

    /// Runs commands for the ticks between rows.
    fn command_tick(&mut self) {
        self.row_tick += 1;
        self.playback_command_handler.tick(self.global_velocity);
        self.sync_global_velocity();
        let events = self.tick_commands();
        let mutes = self.current_mutes();
        let mut out = audible(events, &mutes);
        self.voices.tick(&mut out);
        self.play_scheduled_notes(&mutes, &mut out);
        self.dispatch_messages(out);
    }

    /// Opens the MIDI output port, closing the previous one.
    fn connect_out(&mut self, port: Option<MidiOutputPort>) {
        if let Some(connection) = self.output_connection.take() {
            connection.close();
        }
        self.output_connection = port.and_then(|port| {
            MidiOutput::new(TITLE)
                .ok()?
                .connect(&port, &Utc::now().to_string())
                .ok()
        });
        self.status
            .set_output_connected(self.output_connection.is_some());
        self.send_patches();
    }

    fn set_patch(&mut self, channel: u8, patch: Patch) {
        let Some(current) = self.patches.get_mut(channel as usize) else {
            return;
        };
        if *current == patch {
            return;
        }
        *current = patch;
        self.output_messages(patch.messages(Channel::from_u8(channel).unwrap()));
    }

    /// Muted channels get theirs too, so unmuting one doesn't play the wrong sound.
    fn send_patches(&mut self) {
        let messages = (0..=MIDI_CHANNEL_MAX)
            .flat_map(|channel| {
                self.patches[channel as usize].messages(Channel::from_u8(channel).unwrap())
            })
            .collect();
        self.output_messages(messages);
    }
    /// Swaps in an instrument's effect chain, releasing the notes the old one still holds.
    fn set_effect_chain(&mut self, channel: usize, chain: MidiEffectChain) {
        let Some(slot) = self.effect_chains.get_mut(channel) else {
            return;
        };
        let mut out = vec![];
        std::mem::replace(slot, chain).reset(&mut out);
        self.output_messages(out);
    }

    /// Where playback is for effects; `None` while stopped.
    fn timing(&self) -> Option<Timing> {
        return self.clock.as_ref().map(|_| Timing::new(self.pattern_pulse));
    }

    fn tick_effects(&mut self) {
        let timing = Timing::new(self.pattern_pulse);
        let mut out = vec![];
        for chain in &mut self.effect_chains {
            chain.tick(timing, &mut out);
        }
        self.output_messages(out);
    }

    /// Lets every instrument's effects send what waited for the pulse's own messages.
    fn finish_effects(&mut self) {
        let timing = Timing::new(self.pattern_pulse);
        let mut out = vec![];
        for chain in &mut self.effect_chains {
            chain.after_pulse(timing, &mut out);
        }
        self.output_messages(out);
    }

    fn reset_effects(&mut self) {
        let mut out = vec![];
        for chain in &mut self.effect_chains {
            chain.reset(&mut out);
        }
        self.output_messages(out);
    }

    fn apply_effects(&mut self, event: MidiEvent) -> MidiEvent {
        return match event {
            MidiEvent::Message(message) => {
                let Some(channel) = message_channel(&message) else {
                    return MidiEvent::Message(message);
                };
                let timing = self.timing();
                let mut out = vec![];
                self.effect_chains[channel as usize].process(message, timing, &mut out);
                match out.len() {
                    1 => MidiEvent::Message(out.remove(0)),
                    _ => MidiEvent::Aggregate(out.into_iter().map(MidiEvent::Message).collect()),
                }
            }
            MidiEvent::Aggregate(events) => MidiEvent::Aggregate(
                events
                    .into_iter()
                    .map(|event| self.apply_effects(event))
                    .collect(),
            ),
            MidiEvent::NotesOffAll => MidiEvent::NotesOffAll,
        };
    }

    /// Sends an event through its instruments' effects to the MIDI output.
    fn dispatch(&mut self, event: MidiEvent) {
        let event = self.apply_effects(event);
        self.output(event);
    }
    /// Sends an event straight to the MIDI output and reports it to the UI.
    fn output(&mut self, event: MidiEvent) {
        let _ = self.events.send(event.clone());
        let Some(conn) = &mut self.output_connection else {
            return;
        };
        for message in event.into_messages() {
            let bytes: Vec<u8> = message
                .to_raw_messages()
                .into_iter()
                .flat_map(raw_message_to_bytes)
                .collect();
            let _ = conn.send(&bytes);
        }
    }
    /// Dispatches a batch of messages as one event.
    fn dispatch_messages(&mut self, messages: Vec<Message>) {
        if messages.is_empty() {
            return;
        }
        self.dispatch(MidiEvent::Aggregate(
            messages.into_iter().map(MidiEvent::Message).collect(),
        ));
    }
    /// Outputs a batch of messages as one event, without running them through effects.
    fn output_messages(&mut self, messages: Vec<Message>) {
        if messages.is_empty() {
            return;
        }
        self.output(MidiEvent::Aggregate(
            messages.into_iter().map(MidiEvent::Message).collect(),
        ));
    }
    /// Sends the events queued by the UI.
    fn dispatch_pending(&mut self) {
        let pending: Vec<MidiEvent> = std::mem::take(&mut self.pending_events);
        for event in pending {
            self.dispatch(event);
        }
    }
}

/// A note's velocity: the volume column (00-80) wins, then a velocity slide's value, then full
/// velocity. `None` means the note is silent.
/// A song as the engine plays it, in pulses from its start.
pub struct RenderedSong {
    /// By channel.
    pub messages: [Vec<(u32, Message)>; MIDI_CHANNEL_COUNT],
    /// Every BPM change, starting with the BPM at pulse 0.
    pub tempos: Vec<(u32, u8)>,
}

/// Plays the song once through, from its first position, on an engine of its own without
/// waiting for the clock. It ends where the song length in the Info dialog does, or on an `EF`.
pub fn render_song(project: &Project) -> RenderedSong {
    let (_commands, receiver) = mpsc::channel();
    let (sender, events) = mpsc::channel();
    let mut engine = MtrakEngine::new(receiver, sender, Arc::new(EngineStatus::default()));
    for (index, pattern) in project.patterns.get_patterns().iter().enumerate() {
        engine.apply(EngineCommand::SetPattern(
            PatternId(index as u8),
            Arc::clone(pattern),
        ));
    }
    engine.apply(EngineCommand::SetSequence(project.sequence.clone()));
    for (index, instrument) in project.instruments.iter().enumerate() {
        let channel = index as u8;
        let settings = [
            EngineCommand::SetGlobalVolume {
                channel,
                volume: instrument.volume,
            },
            EngineCommand::SetDefaultCC {
                channel,
                control: instrument.default_cc,
            },
            EngineCommand::SetBendRange {
                channel,
                range: instrument.pitch_wheel_range,
            },
            EngineCommand::SetChannelTranspose {
                channel,
                transpose: instrument.transpose,
            },
            EngineCommand::SetPatch {
                channel,
                patch: instrument.patch,
            },
            EngineCommand::SetEffectChain {
                channel,
                chain: create_chain(&instrument.effects),
            },
        ];
        for command in settings {
            engine.apply(command);
        }
    }
    engine.apply(EngineCommand::SetTranspose(project.transpose));
    engine.apply(EngineCommand::SetBpm(project.bpm));
    engine.apply(EngineCommand::SetSpeed(project.speed));
    engine.apply(EngineCommand::SetGlobalVelocity(project.global_velocity));
    // the patches go out again when playback starts
    events.try_iter().for_each(drop);

    let rows = project.stats().song_rows;
    let mut song = RenderedSong {
        messages: std::array::from_fn(|_| Vec::new()),
        tempos: Vec::new(),
    };
    let record = |song: &mut RenderedSong, engine: &MtrakEngine, pulse: u32| {
        for message in events.try_iter().flat_map(MidiEvent::into_messages) {
            // the all sound off on stop is for live playback; the note offs are enough
            if matches!(message, Message::AllSoundOff(_)) {
                continue;
            }
            if let Some(channel) = message_channel(&message) {
                song.messages[channel as usize].push((pulse, message));
            }
        }
        // stopping puts the song's own tempo back
        let bpm = engine.bpm();
        if engine.clock.is_some() && song.tempos.last().is_none_or(|&(_, last)| last != bpm) {
            song.tempos.push((pulse, bpm));
        }
    };
    engine.apply(EngineCommand::PlaySong(0));
    record(&mut song, &engine, 0);
    let (mut pulse, mut played) = (0, 1);
    while let Some(clock) = &engine.clock {
        pulse += 1;
        let starts_row = clock.tick + 1 >= engine.ticks_per_line() as u32 && engine.row_delay == 0;
        if starts_row && played >= rows {
            engine.stop();
        } else {
            engine.pulse();
            played += starts_row as u32;
        }
        record(&mut song, &engine, pulse);
    }
    return song;
}

pub fn velocity(volume: Option<u8>, glide: Option<u8>) -> Option<u8> {
    let velocity = match volume {
        Some(volume) => volume.min(VELOCITY_MAX),
        None => glide.unwrap_or(VELOCITY_MAX),
    };
    return (velocity > 0).then_some(velocity);
}

/// Drops channel messages for muted channels.
fn audible(events: Vec<MidiEvent>, mutes: &[bool; 16]) -> Vec<Message> {
    return events
        .into_iter()
        .flat_map(MidiEvent::into_messages)
        .filter(|message| !message_channel(message).is_some_and(|c| mutes[c as usize]))
        .collect();
}

/// The channel a channel voice message is sent on; `None` for system messages.
fn message_channel(message: &Message) -> Option<u8> {
    let status = *message
        .to_raw_messages()
        .into_iter()
        .flat_map(raw_message_to_bytes)
        .collect::<Vec<u8>>()
        .first()?;
    return (0x80..=0xEF).contains(&status).then_some(status & 0x0F);
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, mpsc};

    use midi::Channel;

    use super::*;
    use crate::{
        data::{
            commands::{Command, MidiCommand, PlaybackCommand},
            effect::BuiltinEffect,
            midi::BEND_CENTER,
            note::NotePitch,
        },
        engine::effects::{
            MidiEffect, Param, arp, create_chain, create_effect, default_settings, echo, eq,
        },
    };

    /// Drives an engine without a MIDI port and collects every message it would send.
    struct Harness {
        engine: MtrakEngine,
        events: Receiver<MidiEvent>,
        _commands: Sender<EngineCommand>,
    }

    impl Harness {
        fn new(patterns: Vec<Pattern>) -> Self {
            let (commands, receiver) = mpsc::channel();
            let (event_sender, events) = mpsc::channel();
            let mut engine =
                MtrakEngine::new(receiver, event_sender, Arc::new(EngineStatus::default()));
            for (id, pattern) in patterns.into_iter().enumerate() {
                engine.apply(EngineCommand::SetPattern(
                    PatternId(id as u8),
                    Arc::new(pattern),
                ));
            }
            return Self {
                engine,
                events,
                _commands: commands,
            };
        }

        /// Everything sent since the last call, flattened into plain messages.
        fn messages(&self) -> Vec<Message> {
            return self
                .events
                .try_iter()
                .flat_map(MidiEvent::into_messages)
                .collect();
        }

        /// Moves to the next tick in the row and runs it, like the clock does.
        fn command_tick(&mut self) {
            self.engine.clock.as_mut().unwrap().tick += 1;
            self.engine.command_tick();
        }

        /// Pulses the clock through the rest of the row's ticks until the next row has played.
        fn next_row(&mut self) {
            let ticks = self.engine.ticks_per_line();
            let tick = self.engine.clock.as_ref().unwrap().tick;
            for _ in tick..ticks as u32 {
                self.engine.pulse();
            }
        }
    }

    fn note(text: &str) -> Note {
        let mut parts = text.split(' ');
        let kind = match parts.next().unwrap() {
            "===" => NoteKind::Off,
            pitch => NoteKind::On(
                (NotePitch::MIN..=NotePitch::MAX)
                    .map(NotePitch)
                    .find(|p| p.to_string() == pitch)
                    .unwrap(),
            ),
        };
        let instrument = parts.next().map(|i| u8::from_str_radix(i, 16).unwrap());
        let volume = parts
            .next()
            .filter(|v| *v != "--")
            .map(|v| u8::from_str_radix(v, 16).unwrap());
        return Note::new(kind, instrument, volume, Command::default());
    }

    fn command(kind: MidiCommand, value: u8, instrument: u8) -> Note {
        let mut note = Note::empty();
        note.instrument_id = Some(instrument);
        note.command = Command::new(CommandKind::Midi(kind), value);
        return note;
    }

    /// A pattern built from (row, track, note) cells.
    fn pattern(rows: u16, cells: &[(usize, usize, Note)]) -> Pattern {
        let mut pattern = Pattern::new(rows);
        for (row, track, note) in cells {
            pattern.set_event(*row, *track, *note);
        }
        return pattern;
    }

    #[test]
    fn first_row_plays_on_start() {
        let mut harness = Harness::new(vec![pattern(4, &[(0, 0, note("C-4 2 40"))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(
            harness.messages(),
            vec![Message::Start, Message::NoteOn(Channel::Ch3, 60, 0x40)]
        );
    }

    #[test]
    fn midi_clock_is_off_by_default() {
        let mut harness = Harness::new(vec![pattern(2, &[])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        assert!(!harness.messages().contains(&Message::TimingClock));
    }

    #[test]
    fn midi_clock_sends_a_pulse_on_start_and_every_pulse() {
        let mut harness = Harness::new(vec![pattern(2, &[])]);
        harness.engine.apply(EngineCommand::SetMidiClock(true));
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(
            harness.messages(),
            vec![Message::Start, Message::TimingClock]
        );
        harness.next_row();
        let clocks = harness
            .messages()
            .into_iter()
            .filter(|m| *m == Message::TimingClock)
            .count();
        assert_eq!(clocks, 6);
    }

    #[test]
    fn empty_rows_send_nothing() {
        let mut harness = Harness::new(vec![pattern(4, &[])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert!(harness.messages().is_empty());
    }

    #[test]
    fn empty_volume_plays_full_velocity() {
        let mut harness = Harness::new(vec![pattern(4, &[(0, 0, note("C-4 0 --"))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOn(Channel::Ch1, 60, VELOCITY_MAX))
        );
    }

    #[test]
    fn new_note_on_a_track_releases_the_previous_one() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(0, 0, note("C-4 0 7F")), (1, 0, note("E-4 0 7F"))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOff(Channel::Ch1, 60, 0),
                Message::NoteOn(Channel::Ch1, 64, 0x7F),
            ]
        );
    }

    #[test]
    fn note_off_releases_the_track() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(0, 1, note("C-4 5 7F")), (1, 1, note("==="))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOff(Channel::Ch6, 60, 0)]
        );
    }

    #[test]
    fn zero_volume_releases_without_a_new_note() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(0, 0, note("C-4 0 7F")), (1, 0, note("E-4 0 00"))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOff(Channel::Ch1, 60, 0)]
        );
    }

    #[test]
    fn tracks_play_in_track_order_on_their_own_channels() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(0, 2, note("G-4 1 50")), (0, 0, note("C-4 0 40"))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(
            harness.messages(),
            vec![
                Message::Start,
                Message::NoteOn(Channel::Ch1, 60, 0x40),
                Message::NoteOn(Channel::Ch2, 67, 0x50),
            ]
        );
    }

    #[test]
    fn muted_channels_do_not_play() {
        let mut muted = pattern(4, &[(0, 0, note("C-4 3 7F")), (0, 1, note("D-4 4 7F"))]);
        muted.channel_mutes[3] = true;
        let mut harness = Harness::new(vec![muted]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(
            harness.messages(),
            vec![Message::Start, Message::NoteOn(Channel::Ch5, 62, 0x7F)]
        );
    }

    #[test]
    fn set_cc_then_change_cc_sends_control_change() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::SetCC, 74, 1)),
                (1, 0, command(MidiCommand::ChangeCC, 0x20, 1)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(harness.messages(), vec![Message::Start]);
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![Message::ControlChange(Channel::Ch2, 74, 0x10)]
        );
    }

    #[test]
    fn command_on_a_note_row_comes_before_the_note_on() {
        let mut cell = note("C-4 0 7F");
        cell.command = Command::new(CommandKind::Midi(MidiCommand::ChangeCC), 0x10);
        let mut harness = Harness::new(vec![pattern(4, &[(0, 0, cell)])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(
            harness.messages(),
            vec![
                Message::Start,
                Message::ControlChange(Channel::Ch1, 0, 0x08),
                Message::NoteOn(Channel::Ch1, 60, 0x7F),
            ]
        );
    }

    #[test]
    fn tracks_sharing_a_channel_change_their_own_cc() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::SetCC, 74, 0)),
                (0, 1, command(MidiCommand::SetCC, 71, 0)),
                (1, 0, command(MidiCommand::ChangeCC, 2, 0)),
                (1, 1, command(MidiCommand::ChangeCC, 4, 0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![
                Message::ControlChange(Channel::Ch1, 74, 1),
                Message::ControlChange(Channel::Ch1, 71, 2),
            ]
        );
    }

    /// The values of every CC message, in order.
    fn cc_values(messages: &[Message]) -> Vec<u8> {
        return messages
            .iter()
            .filter_map(|m| match m {
                Message::ControlChange(_, _, value) => Some(*value),
                _ => None,
            })
            .collect();
    }

    /// S02 on row 0, a slide from G00 on row 1 to CFF on row 3, all on track 0 and channel 1.
    fn slide_pattern() -> Pattern {
        return pattern(
            8,
            &[
                (0, 0, command(MidiCommand::SetCC, 2, 0)),
                (1, 0, command(MidiCommand::CCSlide, 0x00, 0)),
                (3, 0, command(MidiCommand::ChangeCC, 0xFF, 0)),
            ],
        );
    }

    #[test]
    fn change_cc_scales_values_to_seven_bits() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::ChangeCC, 0xFF, 0)),
                (1, 0, command(MidiCommand::ChangeCC, 0x80, 0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        assert_eq!(cc_values(&harness.messages()), vec![127, 64]);
    }

    #[test]
    fn cc_slide_ramps_once_per_tick_to_the_next_cc() {
        let mut harness = Harness::new(vec![slide_pattern()]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        harness.next_row();
        harness.next_row();
        let messages = harness.messages();
        assert!(
            messages
                .iter()
                .all(|m| matches!(m, Message::ControlChange(Channel::Ch1, 2, _)))
        );
        // two rows of six ticks: the start value, eleven steps, then the target row's value
        assert_eq!(
            cc_values(&messages),
            vec![0, 10, 21, 31, 42, 53, 63, 74, 85, 95, 106, 116, 127]
        );
    }

    #[test]
    fn cc_slide_stops_at_its_target_row() {
        let mut harness = Harness::new(vec![slide_pattern()]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        for _ in 0..3 {
            harness.next_row();
        }
        harness.messages();
        harness.next_row();
        assert!(harness.messages().is_empty());
    }

    #[test]
    fn cc_slides_chain_into_each_other() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::CCSlide, 0x00, 0)),
                (1, 0, command(MidiCommand::CCSlide, 0x0C, 0)),
                (2, 0, command(MidiCommand::ChangeCC, 0x00, 0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.next_row();
        // up to 0C (6 in 7 bit) over a row, then back down over the next
        assert_eq!(
            cc_values(&harness.messages()),
            vec![0, 1, 2, 3, 4, 5, 6, 5, 4, 3, 2, 1, 0]
        );
    }

    #[test]
    fn cc_slide_crosses_into_the_next_pattern() {
        let mut harness = Harness::new(vec![
            pattern(2, &[(1, 0, command(MidiCommand::CCSlide, 0x00, 0))]),
            pattern(2, &[(0, 0, command(MidiCommand::ChangeCC, 0x18, 0))]),
        ]);
        harness.engine.apply(EngineCommand::SetSequence(vec![
            SequenceRow {
                pattern_id: PatternId(0),
                repeats: 1,
            },
            SequenceRow {
                pattern_id: PatternId(1),
                repeats: 1,
            },
        ]));
        harness.engine.apply(EngineCommand::PlaySong(0));
        harness.next_row();
        harness.next_row();
        assert_eq!(cc_values(&harness.messages()), vec![0, 2, 4, 6, 8, 10, 12]);
    }

    #[test]
    fn cc_slide_without_a_target_only_sends_its_value() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::CCSlide, 0x40, 0)),
                (2, 0, command(MidiCommand::SetCC, 7, 0)),
                (3, 0, command(MidiCommand::ChangeCC, 0xFF, 0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.next_row();
        assert_eq!(cc_values(&harness.messages()), vec![0x20]);
    }

    #[test]
    fn stopping_ends_a_running_slide() {
        let mut harness = Harness::new(vec![slide_pattern()]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.engine.apply(EngineCommand::Stop);
        harness.messages();
        harness.engine.command_tick();
        assert!(harness.messages().is_empty());
    }

    #[test]
    fn muted_slide_keeps_going_and_resumes_in_step() {
        let mut muted = slide_pattern();
        muted.channel_mutes[0] = true;
        let mut control = Harness::new(vec![slide_pattern()]);
        let mut harness = Harness::new(vec![slide_pattern()]);
        for h in [&mut control, &mut harness] {
            h.engine.apply(EngineCommand::PlayPattern(PatternId(0)));
            h.next_row();
            h.messages();
        }
        harness
            .engine
            .apply(EngineCommand::SetPattern(PatternId(0), Arc::new(muted)));
        control.next_row();
        harness.next_row();
        assert!(!control.messages().is_empty());
        assert!(harness.messages().is_empty());

        harness.engine.apply(EngineCommand::SetPattern(
            PatternId(0),
            Arc::new(slide_pattern()),
        ));
        control.next_row();
        harness.next_row();
        assert_eq!(harness.messages(), control.messages());
    }

    #[test]
    fn removing_a_track_releases_its_note() {
        let mut wide = Pattern::with_track_count(4, 16);
        wide.set_event(0, 9, note("C-4 2 40"));
        let mut harness = Harness::new(vec![wide]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert!(
            harness
                .messages()
                .iter()
                .any(|m| matches!(m, Message::NoteOn(..)))
        );
        let mut shorter = pattern(4, &[]);
        shorter.set_track_count(4);
        harness
            .engine
            .apply(EngineCommand::SetPattern(PatternId(0), Arc::new(shorter)));
        assert!(
            harness
                .messages()
                .iter()
                .any(|m| matches!(m, Message::NoteOff(..)))
        );
    }

    #[test]
    fn commands_on_muted_channels_still_update_state() {
        let mut muted = pattern(
            4,
            &[
                (0, 0, command(MidiCommand::SetCC, 74, 0)),
                (1, 0, command(MidiCommand::ChangeCC, 0x40, 0)),
            ],
        );
        muted.channel_mutes[0] = true;
        let mut harness = Harness::new(vec![muted]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(harness.messages(), vec![Message::Start]);
        harness.engine.apply(EngineCommand::SetPattern(
            PatternId(0),
            Arc::new(pattern(
                4,
                &[(1, 0, command(MidiCommand::ChangeCC, 0x40, 0))],
            )),
        ));
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![Message::ControlChange(Channel::Ch1, 74, 0x20)]
        );
    }

    #[test]
    fn zero_volume_rows_still_run_their_command() {
        let mut cell = note("C-4 0 00");
        cell.command = Command::new(CommandKind::Midi(MidiCommand::ChangeCC), 0x40);
        let mut harness = Harness::new(vec![pattern(4, &[(0, 0, cell)])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(
            harness.messages(),
            vec![
                Message::Start,
                Message::ControlChange(Channel::Ch1, 0, 0x20)
            ]
        );
    }

    /// A note cell that also has a MIDI command.
    fn with_command(mut cell: Note, kind: MidiCommand, value: u8) -> Note {
        cell.command = Command::new(CommandKind::Midi(kind), value);
        return cell;
    }

    /// The velocity of every note on, in order.
    fn note_velocities(messages: &[Message]) -> Vec<u8> {
        return messages
            .iter()
            .filter_map(|m| match m {
                Message::NoteOn(_, _, velocity) => Some(*velocity),
                _ => None,
            })
            .collect();
    }

    #[test]
    fn velocity_slide_ramps_the_velocity_of_notes() {
        let mut harness = Harness::new(vec![pattern(
            8,
            &[
                (
                    0,
                    0,
                    with_command(note("C-4 0 --"), MidiCommand::VelocitySlide, 0x20),
                ),
                (1, 0, note("C-4 0 --")),
                (2, 0, note("C-4 0 --")),
                (3, 0, note("C-4 0 --")),
                (
                    4,
                    0,
                    with_command(note("C-4 0 --"), MidiCommand::ChangeCC, 0xA0),
                ),
                (5, 0, note("C-4 0 --")),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        for _ in 0..5 {
            harness.next_row();
        }
        let messages = harness.messages();
        // 20 -> A0 over four rows, then back to the empty volume column's full velocity
        assert_eq!(note_velocities(&messages), vec![16, 32, 48, 64, 80, 127]);
        // only the target row's own CC; the velocity slide sends nothing
        assert_eq!(cc_values(&messages), vec![80]);
    }

    #[test]
    fn velocity_slide_sends_nothing_by_itself() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::VelocitySlide, 0x00, 0)),
                (2, 0, command(MidiCommand::VelocitySlide, 0xFF, 0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(harness.messages(), vec![Message::Start]);
        harness.next_row();
        harness.next_row();
        harness.next_row();
        assert!(harness.messages().is_empty());
    }

    #[test]
    fn velocity_slide_lands_on_a_cc_target() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::VelocitySlide, 0x20, 0)),
                (
                    2,
                    0,
                    with_command(note("C-4 0 --"), MidiCommand::ChangeCC, 0xA0),
                ),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![
                Message::ControlChange(Channel::Ch1, 0, 80),
                Message::NoteOn(Channel::Ch1, 60, 80),
            ]
        );
    }

    #[test]
    fn volume_column_wins_during_a_velocity_slide() {
        let mut harness = Harness::new(vec![pattern(
            8,
            &[
                (0, 0, command(MidiCommand::VelocitySlide, 0x20, 0)),
                (1, 0, note("C-4 0 10")),
                (2, 0, note("C-4 0 --")),
                (4, 0, command(MidiCommand::VelocitySlide, 0xA0, 0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![0x10, 48]);
    }

    #[test]
    fn set_cc_does_not_end_a_velocity_slide() {
        let mut harness = Harness::new(vec![pattern(
            8,
            &[
                (0, 0, command(MidiCommand::VelocitySlide, 0x20, 0)),
                (1, 0, command(MidiCommand::SetCC, 5, 0)),
                (2, 0, note("C-4 0 --")),
                (4, 0, command(MidiCommand::VelocitySlide, 0xA0, 0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![48]);
    }

    #[test]
    fn cc_velocity_slide_drives_the_cc_and_note_velocity() {
        let mut harness = Harness::new(vec![pattern(
            8,
            &[
                (0, 0, command(MidiCommand::SetCC, 7, 0)),
                (
                    1,
                    0,
                    with_command(note("C-4 0 --"), MidiCommand::CCVelocitySlide, 0x40),
                ),
                (2, 0, note("C-4 0 --")),
                (3, 0, command(MidiCommand::ChangeCC, 0xFF, 0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        let first_row = harness.messages();
        assert_eq!(
            first_row[..2],
            [
                Message::ControlChange(Channel::Ch1, 7, 32),
                Message::NoteOn(Channel::Ch1, 60, 32),
            ]
        );
        harness.next_row();
        harness.next_row();
        let messages = [first_row, harness.messages()].concat();
        assert_eq!(note_velocities(&messages), vec![32, 79]);
        let values = cc_values(&messages);
        assert_eq!(values.first(), Some(&32));
        assert_eq!(values.last(), Some(&127));
        assert!(values.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            messages
                .iter()
                .all(|m| !matches!(m, Message::ControlChange(_, control, _) if *control != 7))
        );
    }

    #[test]
    fn stop_recenters_pitch_bend_and_clears_pressure() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::PitchBend, 0xFF, 3)),
                (0, 1, command(MidiCommand::AfterTouch, 0x80, 3)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(
            harness.messages(),
            vec![
                Message::Start,
                Message::PitchBend(Channel::Ch4, 16383),
                Message::ChannelPressure(Channel::Ch4, 64),
            ]
        );
        harness.engine.apply(EngineCommand::Stop);
        let messages = harness.messages();
        assert_eq!(
            messages[..3],
            [
                Message::Stop,
                Message::PitchBend(Channel::Ch4, 8192),
                Message::ChannelPressure(Channel::Ch4, 0),
            ]
        );
    }

    #[test]
    fn muted_bend_is_not_sent_but_still_reset_on_stop() {
        let mut muted = pattern(4, &[(0, 0, command(MidiCommand::PitchBend, 0x00, 2))]);
        muted.channel_mutes[2] = true;
        let mut harness = Harness::new(vec![muted]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(harness.messages(), vec![Message::Start]);
        harness.engine.apply(EngineCommand::Stop);
        assert_eq!(
            harness.messages()[1],
            Message::PitchBend(Channel::Ch3, 8192)
        );
    }

    #[test]
    fn end_slide_lands_a_velocity_slide_and_stops() {
        let mut harness = Harness::new(vec![pattern(
            8,
            &[
                (
                    0,
                    0,
                    with_command(note("C-4 0 --"), MidiCommand::VelocitySlide, 0x20),
                ),
                (1, 0, note("C-4 0 --")),
                (
                    2,
                    0,
                    with_command(note("C-4 0 --"), MidiCommand::EndSlide, 0xA0),
                ),
                (3, 0, note("C-4 0 --")),
                (
                    4,
                    0,
                    with_command(note("C-4 0 --"), MidiCommand::VelocitySlide, 0x40),
                ),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        for _ in 0..4 {
            harness.next_row();
        }
        let messages = harness.messages();
        // the later V40 is a separate slide: the E row lands on A0 and row 3 is back to full
        assert_eq!(note_velocities(&messages), vec![16, 48, 80, 127, 32]);
        assert!(cc_values(&messages).is_empty());
    }

    #[test]
    fn end_slide_lands_a_cc_slide() {
        let mut ended = slide_pattern();
        ended.set_event(3, 0, command(MidiCommand::EndSlide, 0xFF, 0));
        let mut harness = Harness::new(vec![ended]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        for _ in 0..3 {
            harness.next_row();
        }
        assert_eq!(
            cc_values(&harness.messages()),
            vec![0, 10, 21, 31, 42, 53, 63, 74, 85, 95, 106, 116, 127]
        );
        harness.next_row();
        assert!(harness.messages().is_empty());
    }

    #[test]
    fn end_slide_lands_both_outputs_of_a_cc_velocity_slide() {
        let mut harness = Harness::new(vec![pattern(
            8,
            &[
                (0, 0, command(MidiCommand::SetCC, 7, 0)),
                (1, 0, command(MidiCommand::CCVelocitySlide, 0x40, 0)),
                (
                    2,
                    0,
                    with_command(note("C-4 0 --"), MidiCommand::EndSlide, 0xC0),
                ),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        harness.next_row();
        let messages = harness.messages();
        assert_eq!(
            messages[messages.len() - 2..],
            [
                Message::ControlChange(Channel::Ch1, 7, 0x60),
                Message::NoteOn(Channel::Ch1, 60, 0x60),
            ]
        );
    }

    #[test]
    fn end_slide_without_a_running_slide_does_nothing() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::SetCC, 7, 0)),
                (
                    1,
                    0,
                    with_command(note("C-4 0 --"), MidiCommand::EndSlide, 0x40),
                ),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOn(Channel::Ch1, 60, VELOCITY_MAX)]
        );
    }

    #[test]
    fn pattern_loop_replays_row_zero() {
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, note("C-4 0 7F"))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOff(Channel::Ch1, 60, 0),
                Message::NoteOn(Channel::Ch1, 60, 0x7F),
            ]
        );
    }

    #[test]
    fn pattern_loops_after_the_last_row() {
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, note("C-4 0 7F"))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        harness.next_row();
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOn(Channel::Ch1, 60, 0x7F))
        );
        assert_eq!(harness.engine.mode, PlayMode::Pattern);
    }

    #[test]
    fn song_moves_to_the_next_sequence_row() {
        let mut harness = Harness::new(vec![
            pattern(1, &[(0, 0, note("C-4 0 7F"))]),
            pattern(1, &[(0, 0, note("D-4 0 7F"))]),
        ]);
        harness.engine.apply(EngineCommand::SetSequence(vec![
            SequenceRow {
                pattern_id: PatternId(0),
                repeats: 2,
            },
            SequenceRow {
                pattern_id: PatternId(1),
                repeats: 1,
            },
        ]));
        harness.engine.apply(EngineCommand::PlaySong(0));
        harness.messages();
        harness.next_row();
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOn(Channel::Ch1, 60, 0x7F))
        );
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOff(Channel::Ch1, 60, 0),
                Message::NoteOn(Channel::Ch1, 62, 0x7F),
            ]
        );
    }

    #[test]
    fn stop_releases_held_notes_then_silences_everything() {
        let mut harness = Harness::new(vec![pattern(4, &[(0, 0, note("C-4 0 7F"))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.engine.apply(EngineCommand::Stop);
        let messages = harness.messages();
        assert_eq!(
            messages[..2],
            [Message::Stop, Message::NoteOff(Channel::Ch1, 60, 0)]
        );
        assert_eq!(messages.len(), 2 + MIDI_CHANNEL_MAX as usize + 1);
        assert!(
            messages[2..]
                .iter()
                .all(|m| matches!(m, Message::AllSoundOff(_)))
        );
    }

    #[test]
    fn playing_a_missing_pattern_stops() {
        let mut harness = Harness::new(vec![]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(3)));
        assert_eq!(harness.messages()[0], Message::Stop);
        assert!(harness.engine.clock.is_none());
    }

    fn tempo(value: u8) -> Note {
        let mut note = Note::empty();
        note.command = Command::new(CommandKind::Playback(PlaybackCommand::SetTempo), value);
        return note;
    }

    fn extended(mut cell: Note, value: u8) -> Note {
        cell.command = Command::new(CommandKind::Playback(PlaybackCommand::Extended), value);
        return cell;
    }

    fn delayed(cell: Note, value: u8) -> Note {
        return extended(cell, value);
    }

    fn cut(cell: Note, value: u8) -> Note {
        return extended(cell, value);
    }

    #[test]
    fn delayed_note_plays_on_its_tick() {
        let mut harness =
            Harness::new(vec![pattern(2, &[(0, 0, delayed(note("C-4 0 40"), 0xD2))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(harness.messages(), vec![Message::Start]);
        harness.command_tick();
        assert!(harness.messages().is_empty());
        harness.command_tick();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOn(Channel::Ch1, 60, 0x40)]
        );
    }

    #[test]
    fn delayed_note_keeps_the_previous_note_until_it_plays() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, note("C-4 0 40")),
                (1, 0, delayed(note("D-4 0 40"), 0xD3)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        harness.command_tick();
        harness.command_tick();
        assert!(harness.messages().is_empty());
        harness.command_tick();
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOff(Channel::Ch1, 60, 0),
                Message::NoteOn(Channel::Ch1, 62, 0x40)
            ]
        );
    }

    #[test]
    fn delayed_note_off_releases_on_its_tick() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(0, 0, note("C-4 0 40")), (1, 0, delayed(note("==="), 0xD1))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        harness.command_tick();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOff(Channel::Ch1, 60, 0)]
        );
    }

    #[test]
    fn delay_longer_than_the_row_never_plays() {
        let mut harness =
            Harness::new(vec![pattern(2, &[(0, 0, delayed(note("C-4 0 40"), 0xD6))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.next_row();
        assert!(note_velocities(&harness.messages()).is_empty());
    }

    #[test]
    fn late_delay_10_plays_straight_away() {
        let mut harness =
            Harness::new(vec![pattern(2, &[(0, 0, delayed(note("C-4 0 40"), 0xD0))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(
            harness.messages(),
            vec![Message::Start, Message::NoteOn(Channel::Ch1, 60, 0x40)]
        );
    }

    fn retriggered(mut cell: Note, every: u8) -> Note {
        cell.command = Command::new(CommandKind::Playback(PlaybackCommand::Retrig), every);
        return cell;
    }

    /// The ticks of the current row that send a note on, starting with the row itself.
    fn note_on_ticks(harness: &mut Harness) -> Vec<u32> {
        let ticks = harness.engine.ticks_per_line();
        let mut played = vec![];
        for tick in 0..ticks as u32 {
            if tick > 0 {
                harness.command_tick();
            }
            if !note_velocities(&harness.messages()).is_empty() {
                played.push(tick);
            }
        }
        return played;
    }

    #[test]
    fn retrig_plays_on_the_row_then_every_interval() {
        for (every, expected) in [
            (1, vec![0, 1, 2, 3, 4, 5]),
            (2, vec![0, 2, 4]),
            (3, vec![0, 3]),
            (6, vec![0]),
        ] {
            let mut harness = Harness::new(vec![pattern(
                2,
                &[(0, 0, retriggered(note("C-4 0 40"), every))],
            )]);
            harness
                .engine
                .apply(EngineCommand::PlayPattern(PatternId(0)));
            assert_eq!(note_on_ticks(&mut harness), expected, "R{every:02X}");
        }
    }

    #[test]
    fn retrig_changes_the_velocity_of_each_repeat() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(0, 0, retriggered(note("C-4 0"), 0x13))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![127, 125, 123]);
    }

    #[test]
    fn retrig_down_to_silence_stops_sending_notes() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(0, 0, retriggered(note("C-4 0"), 0x51))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![127, 95, 63, 31]);
    }

    #[test]
    fn retrig_stops_at_the_next_row() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(0, 0, retriggered(note("C-4 0 40"), 2))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        assert!(note_on_ticks(&mut harness).is_empty());
    }

    #[test]
    fn retrig_00_without_an_earlier_retrig_repeats_every_tick() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(0, 0, retriggered(note("C-4 0 40"), 0))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(note_on_ticks(&mut harness), vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn retrig_zeros_reuse_the_tracks_last_interval_and_velocity_change() {
        let mut empty = Note::empty();
        empty.instrument_id = Some(0);
        let mut harness = Harness::new(vec![pattern(
            3,
            &[
                (
                    0,
                    0,
                    with_command_value(retriggered(note("C-4 0"), 3), 0x33),
                ),
                (1, 0, with_command_value(retriggered(empty, 0), 0x00)),
                (2, 0, with_command_value(retriggered(empty, 0), 0x12)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let mut velocities = note_velocities(&harness.messages());
        for _ in 0..3 {
            harness.next_row();
            velocities.extend(note_velocities(&harness.messages()));
        }
        // R33: every 3 ticks counting the row start, -8; R00: the same; R12: every 2, -2
        assert_eq!(velocities[..8], [127, 119, 111, 103, 95, 93, 91, 89]);
    }

    #[test]
    fn retrig_with_a_volume_plays_every_hit_at_that_volume() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(0, 0, retriggered(note("C-4 0 40"), 0x92))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![0x40, 0x40, 0x40]);
    }

    #[test]
    fn retrigs_like_the_reported_pattern_repeat_the_note() {
        let mut empty = Note::empty();
        empty.instrument_id = Some(2);
        let retrig = with_command_value(retriggered(empty, 0), 0xA0);
        let mut harness = Harness::new(vec![pattern(
            5,
            &[
                (0, 0, note("C-5 2 01")),
                (1, 0, retrig),
                (2, 0, retrig),
                (3, 0, retrig),
                (4, 0, retrig),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(note_on_ticks(&mut harness), vec![0, 1, 2, 3, 4, 5]);
    }

    fn legato(mut cell: Note, value: u8) -> Note {
        cell.command = Command::new(CommandKind::Playback(PlaybackCommand::Legato), value);
        return cell;
    }

    #[test]
    fn legato_on_the_row_starts_the_new_note_before_releasing_the_old() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, note("C-4 0 40")),
                (1, 0, legato(note("D-4 0 40"), 0x00)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOn(Channel::Ch1, 62, 0x40),
                Message::NoteOff(Channel::Ch1, 60, 0),
            ]
        );
    }

    #[test]
    fn legato_1x_keeps_the_previous_note_for_x_ticks() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, note("C-4 0 40")),
                (1, 0, legato(note("D-4 0 40"), 0x12)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOn(Channel::Ch1, 62, 0x40)]
        );
        harness.command_tick();
        assert!(harness.messages().is_empty());
        harness.command_tick();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOff(Channel::Ch1, 60, 0)]
        );
    }

    #[test]
    fn legato_0x_starts_the_note_x_ticks_before_its_row() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, note("C-4 0 40")),
                (1, 0, legato(note("D-4 0 40"), 0x02)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        for _ in 0..3 {
            harness.command_tick();
        }
        assert!(harness.messages().is_empty());
        harness.command_tick();
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOn(Channel::Ch1, 62, 0x40),
                Message::NoteOff(Channel::Ch1, 60, 0),
            ]
        );
        harness.command_tick();
        harness.next_row();
        assert!(note_velocities(&harness.messages()).is_empty());
    }

    #[test]
    fn early_legato_looks_ahead_into_the_next_loop() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, legato(note("D-4 0 40"), 0x01)),
                (1, 0, note("C-4 0 40")),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        for _ in 0..5 {
            harness.command_tick();
        }
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOn(Channel::Ch1, 62, 0x40),
                Message::NoteOff(Channel::Ch1, 60, 0),
            ]
        );
    }

    #[test]
    fn cut_releases_the_note_on_its_tick() {
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, cut(note("C-4 0 40"), 0xC3))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(
            harness.messages(),
            vec![Message::Start, Message::NoteOn(Channel::Ch1, 60, 0x40)]
        );
        harness.command_tick();
        harness.command_tick();
        assert!(harness.messages().is_empty());
        harness.command_tick();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOff(Channel::Ch1, 60, 0)]
        );
    }

    #[test]
    fn cut_without_a_note_cuts_the_playing_note() {
        let cut = cut(Note::empty(), 0xC1);
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, note("C-4 0 40")), (1, 0, cut)])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        harness.command_tick();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOff(Channel::Ch1, 60, 0)]
        );
    }

    #[test]
    fn cut_on_tick_0_releases_without_playing_the_cell() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, note("C-4 0 40")),
                (1, 0, cut(note("D-4 0 40"), 0xC0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOff(Channel::Ch1, 60, 0)]
        );
    }

    #[test]
    fn cut_past_the_end_of_the_row_never_happens() {
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, cut(note("C-4 0 40"), 0xC6))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        for _ in 1..6 {
            harness.command_tick();
        }
        assert!(harness.messages().is_empty());
    }

    #[test]
    fn early_delay_starts_the_note_before_its_row() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, note("C-4 0 40")),
                (1, 0, delayed(note("D-4 0 40"), 0x82)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        for _ in 0..3 {
            harness.command_tick();
        }
        assert!(harness.messages().is_empty());
        harness.command_tick();
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOff(Channel::Ch1, 60, 0),
                Message::NoteOn(Channel::Ch1, 62, 0x40),
            ]
        );
        harness.command_tick();
        harness.next_row();
        assert!(note_velocities(&harness.messages()).is_empty());
    }

    #[test]
    fn cut_also_stops_a_held_over_note() {
        let mut harness = Harness::new(vec![pattern(
            3,
            &[
                (0, 0, note("C-4 0 40")),
                (1, 0, legato(note("D-4 0 40"), 0x1F)),
                (2, 0, cut(Note::empty(), 0xC0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        harness.next_row();
        let messages = harness.messages();
        assert!(messages.contains(&Message::NoteOff(Channel::Ch1, 60, 0)));
        assert!(messages.contains(&Message::NoteOff(Channel::Ch1, 62, 0)));
    }

    #[test]
    fn early_note_keeps_a_late_delay_on_the_row_before() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, delayed(note("C-4 0 40"), 0xD3)),
                (1, 0, legato(note("D-4 0 40"), 0x02)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        for _ in 0..4 {
            harness.command_tick();
        }
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOn(Channel::Ch1, 60, 0x40),
                Message::NoteOn(Channel::Ch1, 62, 0x40),
                Message::NoteOff(Channel::Ch1, 60, 0),
            ]
        );
    }

    #[test]
    fn early_note_drops_the_rest_of_a_retrig() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, retriggered(note("C-4 0 40"), 0x01)),
                (1, 0, legato(note("D-4 0 40"), 0x02)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        for _ in 0..5 {
            harness.command_tick();
        }
        let pitches: Vec<u8> = harness
            .messages()
            .iter()
            .filter_map(|m| match m {
                Message::NoteOn(_, pitch, _) => Some(*pitch),
                _ => None,
            })
            .collect();
        assert_eq!(pitches, vec![60, 60, 60, 62]);
    }

    #[test]
    fn early_note_uses_the_mutes_of_its_own_pattern() {
        let mut muted = pattern(1, &[(0, 0, delayed(note("D-4 0 40"), 0x82))]);
        muted.channel_mutes[0] = true;
        let mut harness = Harness::new(vec![pattern(1, &[(0, 0, note("C-4 0 40"))]), muted]);
        harness.engine.apply(EngineCommand::SetSequence(vec![
            SequenceRow {
                pattern_id: PatternId(0),
                repeats: 1,
            },
            SequenceRow {
                pattern_id: PatternId(1),
                repeats: 1,
            },
        ]));
        harness.engine.apply(EngineCommand::PlaySong(0));
        harness.messages();
        for _ in 0..5 {
            harness.command_tick();
        }
        assert!(note_velocities(&harness.messages()).is_empty());
    }

    #[test]
    fn a_row_changed_after_its_note_started_early_still_plays() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, note("C-4 0 40")),
                (1, 0, delayed(note("D-4 0 40"), 0x82)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        for _ in 0..5 {
            harness.command_tick();
        }
        harness.engine.apply(EngineCommand::SetPattern(
            PatternId(0),
            Arc::new(pattern(
                2,
                &[(0, 0, note("C-4 0 40")), (1, 0, note("E-4 0 40"))],
            )),
        ));
        harness.messages();
        harness.next_row();
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOn(Channel::Ch1, 64, 0x40))
        );
    }

    #[test]
    fn stopping_drops_a_pending_delayed_note() {
        let mut harness =
            Harness::new(vec![pattern(2, &[(0, 0, delayed(note("C-4 0 40"), 0xD2))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.engine.apply(EngineCommand::Stop);
        assert!(harness.engine.scheduled_notes.iter().all(Option::is_none));
    }

    #[test]
    fn tempo_carries_over_into_the_next_pattern() {
        let mut harness = Harness::new(vec![
            pattern(1, &[(0, 0, tempo(0x90)), (0, 1, tempo(0x03))]),
            pattern(2, &[(1, 0, tempo(0x00))]),
        ]);
        harness.engine.apply(EngineCommand::SetBpm(0x60));
        harness.engine.apply(EngineCommand::SetSequence(vec![
            SequenceRow {
                pattern_id: PatternId(0),
                repeats: 1,
            },
            SequenceRow {
                pattern_id: PatternId(1),
                repeats: 1,
            },
        ]));
        harness.engine.apply(EngineCommand::PlaySong(0));
        assert_eq!(harness.engine.bpm(), 0x90);
        harness.next_row();
        assert_eq!(harness.engine.position.pattern.0, 1);
        assert_eq!(harness.engine.bpm(), 0x90);
        assert_eq!(harness.engine.ticks_per_line(), 3);
        harness.next_row();
        assert_eq!(harness.engine.bpm(), 0x60);
        assert_eq!(harness.engine.ticks_per_line(), 6);
    }

    #[test]
    fn tempo_applies_from_its_own_row() {
        let mut harness = Harness::new(vec![pattern(4, &[(0, 0, tempo(0xFA))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let next_pulse = harness.engine.clock.as_ref().unwrap().next_pulse;
        harness.engine.pulse();
        let clock = harness.engine.clock.as_ref().unwrap();
        assert_eq!(clock.next_pulse - next_pulse, pulse_duration(0xFA));
    }

    #[test]
    fn stopping_goes_back_to_the_song_tempo() {
        let mut harness = Harness::new(vec![pattern(4, &[(0, 0, tempo(0x90))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.engine.apply(EngineCommand::Stop);
        assert_eq!(harness.engine.bpm(), DEFAULT_BPM);
    }

    #[test]
    fn velocity_maps_volume_column() {
        assert_eq!(velocity(None, None), Some(VELOCITY_MAX));
        assert_eq!(velocity(Some(0), None), None);
        assert_eq!(velocity(Some(0x40), None), Some(0x40));
        assert_eq!(velocity(Some(0x80), None), Some(VELOCITY_MAX));
    }

    #[test]
    fn volume_column_wins_over_a_velocity_slide() {
        assert_eq!(velocity(Some(0x10), Some(0x60)), Some(0x10));
        assert_eq!(velocity(None, Some(0x60)), Some(0x60));
        assert_eq!(velocity(None, Some(0)), None);
    }
    /// A harness following the clock input, with a song playing each pattern once.
    fn synced(patterns: Vec<Pattern>) -> Harness {
        let sequence = (0..patterns.len())
            .map(|id| SequenceRow {
                pattern_id: PatternId(id as u8),
                repeats: 1,
            })
            .collect();
        let mut harness = Harness::new(patterns);
        harness.engine.apply(EngineCommand::SetSequence(sequence));
        harness
            .engine
            .apply(EngineCommand::SetClockSource(ClockSource::External));
        return harness;
    }

    /// Sends `count` clock input pulses, 20ms apart, after `from` microseconds.
    fn external_pulses(harness: &mut Harness, from: u64, count: u64) {
        for i in 0..count {
            harness
                .engine
                .apply(EngineCommand::ExternalClock(from + i * 20_000));
        }
    }

    #[test]
    fn synced_start_waits_for_its_first_pulse() {
        let mut harness = synced(vec![pattern(2, &[(0, 0, note("C-4 0 40"))])]);
        harness.engine.apply(EngineCommand::ExternalStart);
        assert!(harness.messages().is_empty());
        external_pulses(&mut harness, 0, 1);
        assert_eq!(
            harness.messages(),
            vec![Message::Start, Message::NoteOn(Channel::Ch1, 60, 0x40)]
        );
    }

    #[test]
    fn synced_rows_follow_the_clock_input() {
        let mut harness = synced(vec![pattern(2, &[(1, 0, note("D-4 0 40"))])]);
        harness.engine.apply(EngineCommand::ExternalStart);
        external_pulses(&mut harness, 0, 6);
        harness.messages();
        assert_eq!(harness.engine.position.row, 0);
        external_pulses(&mut harness, 120_000, 1);
        assert_eq!(harness.engine.position.row, 1);
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOn(Channel::Ch1, 62, 0x40)]
        );
    }

    #[test]
    fn synced_row_runs_its_command_ticks_before_the_next_row() {
        let mut harness = synced(vec![pattern(2, &[(0, 0, delayed(note("C-4 0 40"), 0xD2))])]);
        harness.engine.apply(EngineCommand::ExternalStart);
        external_pulses(&mut harness, 0, 6 + 1);
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOn(Channel::Ch1, 60, 0x40))
        );
    }

    #[test]
    fn synced_continue_picks_up_on_the_next_tick() {
        let mut harness = synced(vec![pattern(4, &[(2, 0, note("E-4 0 40"))])]);
        harness.engine.apply(EngineCommand::ExternalStart);
        // stops on tick 1 of row 1
        external_pulses(&mut harness, 0, 6 + 2);
        harness.engine.apply(EngineCommand::ExternalStop);
        assert_eq!(harness.engine.mode, PlayMode::Paused);
        harness.messages();
        harness.engine.apply(EngineCommand::ExternalContinue);
        external_pulses(&mut harness, 1_000_000, 1);
        let messages = harness.messages();
        assert_eq!(messages[0], Message::Continue);
        assert_eq!(harness.engine.position.row, 1);
        assert_eq!(harness.engine.clock.as_ref().unwrap().tick, 2);
        external_pulses(&mut harness, 1_020_000, 4);
        assert_eq!(harness.engine.position.row, 2);
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOn(Channel::Ch1, 64, 0x40))
        );
    }

    #[test]
    fn switching_pattern_replaces_the_early_notes_of_the_old_next_row() {
        let mut harness = Harness::new(vec![
            pattern(2, &[(1, 0, delayed(note("C-4 0 40"), 0x82))]),
            pattern(2, &[]),
        ]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness
            .engine
            .apply(EngineCommand::SwitchPattern(PatternId(1)));
        harness.messages();
        harness.next_row();
        assert!(note_velocities(&harness.messages()).is_empty());
    }

    #[test]
    fn synced_start_plays_the_song_after_a_local_pattern_play() {
        let mut harness = synced(vec![pattern(1, &[]), pattern(1, &[])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(1)));
        harness.engine.apply(EngineCommand::Stop);
        harness.engine.apply(EngineCommand::ExternalStart);
        external_pulses(&mut harness, 0, 1);
        assert_eq!(harness.engine.mode, PlayMode::Song);
        assert!(harness.engine.position.pattern == PatternId(0));
        external_pulses(&mut harness, 20_000, 6);
        assert!(harness.engine.position.pattern == PatternId(1));
    }

    #[test]
    fn synced_continue_after_a_local_pattern_play_starts_the_song() {
        let mut harness = synced(vec![pattern(4, &[]), pattern(4, &[])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(1)));
        harness.engine.apply(EngineCommand::Stop);
        harness.engine.apply(EngineCommand::ExternalContinue);
        external_pulses(&mut harness, 0, 1);
        assert_eq!(harness.engine.mode, PlayMode::Song);
        assert!(harness.engine.position.pattern == PatternId(0));
        assert_eq!(harness.engine.position.row, 0);
    }

    #[test]
    fn synced_pulse_period_follows_the_clock_input() {
        let mut harness = synced(vec![pattern(2, &[])]);
        for i in 0..100 {
            harness
                .engine
                .apply(EngineCommand::ExternalClock(i * 10_000));
        }
        let period = harness.engine.pulse_duration();
        assert!(period > Duration::from_micros(9_900) && period < Duration::from_micros(10_100));
    }

    #[test]
    fn internal_clock_ignores_the_clock_input() {
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, note("C-4 0 40"))])]);
        harness.engine.apply(EngineCommand::ExternalStart);
        external_pulses(&mut harness, 0, 1);
        assert!(harness.messages().is_empty());
        assert_eq!(harness.engine.mode, PlayMode::Paused);
    }

    #[test]
    fn local_play_while_synced_keeps_the_measured_tempo() {
        let mut harness = synced(vec![pattern(4, &[])]);
        for i in 0..100 {
            harness
                .engine
                .apply(EngineCommand::ExternalClock(i * 10_000));
        }
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(harness.engine.mode, PlayMode::Pattern);
        assert!(!harness.engine.clock.as_ref().unwrap().follows_input);
        let period = harness.engine.pulse_duration();
        assert!(period > Duration::from_micros(9_900) && period < Duration::from_micros(10_100));
        external_pulses(&mut harness, 2_000_000, 6);
        assert_eq!(harness.engine.position.row, 0);
        harness.engine.apply(EngineCommand::ExternalStop);
        assert_eq!(harness.engine.mode, PlayMode::Pattern);
    }

    #[test]
    fn switching_to_sync_starts_from_the_song_tempo() {
        let mut harness = Harness::new(vec![pattern(2, &[])]);
        harness.engine.apply(EngineCommand::SetBpm(150));
        harness
            .engine
            .apply(EngineCommand::SetClockSource(ClockSource::External));
        assert_eq!(harness.engine.pulse_duration(), pulse_duration(150));
        assert_eq!(harness.engine.status.synced_bpm(), 150);
    }

    #[test]
    fn synced_bpm_is_measured_from_the_clock_input() {
        let mut harness = synced(vec![pattern(2, &[])]);
        for i in 0..100 {
            harness
                .engine
                .apply(EngineCommand::ExternalClock(i * 20_000));
        }
        assert_eq!(harness.engine.status.synced_bpm(), 125);
    }

    #[test]
    fn song_position_sets_where_continue_plays() {
        let mut harness = Harness::new(vec![
            pattern(4, &[]),
            pattern(4, &[(1, 0, note("G-4 0 40"))]),
        ]);
        harness.engine.apply(EngineCommand::SetSequence(vec![
            SequenceRow {
                pattern_id: PatternId(0),
                repeats: 2,
            },
            SequenceRow {
                pattern_id: PatternId(1),
                repeats: 1,
            },
        ]));
        harness
            .engine
            .apply(EngineCommand::SetClockSource(ClockSource::External));
        harness.engine.apply(EngineCommand::ExternalSongPosition(9));
        harness.engine.apply(EngineCommand::ExternalContinue);
        external_pulses(&mut harness, 0, 1);
        assert_eq!(harness.engine.position.sequence_index, 1);
        assert_eq!(harness.engine.position.row, 1);
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOn(Channel::Ch1, 67, 0x40))
        );
    }

    #[test]
    fn song_position_wraps_around_the_song() {
        let mut harness = synced(vec![pattern(4, &[]), pattern(2, &[])]);
        harness.engine.apply(EngineCommand::ExternalSongPosition(8));
        harness.engine.apply(EngineCommand::ExternalContinue);
        external_pulses(&mut harness, 0, 1);
        assert_eq!(harness.engine.mode, PlayMode::Song);
        assert!(harness.engine.position.pattern == PatternId(0));
        assert_eq!(harness.engine.position.row, 2);
    }

    #[test]
    fn synced_bpm_holds_steady_through_jitter() {
        let mut harness = synced(vec![pattern(2, &[])]);
        let mut shown = Vec::new();
        for i in 0..200u64 {
            let jitter = [0, 1_000, 0, 0, 1_000, 0, 0, 0][i as usize % 8];
            harness
                .engine
                .apply(EngineCommand::ExternalClock(i * 20_833 + jitter));
            if i > PULSES_PER_QUARTER as u64 {
                shown.push(harness.engine.status.synced_bpm());
            }
        }
        assert!(shown.iter().all(|&bpm| bpm == 120));
    }

    #[test]
    fn reconnecting_the_clock_input_restarts_the_measurement() {
        let mut harness = synced(vec![pattern(2, &[])]);
        external_pulses(&mut harness, 5_000_000, 30);
        external_pulses(&mut harness, 0, 30);
        assert_eq!(
            harness.engine.pulse_duration(),
            Duration::from_micros(20_000)
        );
    }

    fn with_speed(mut harness: Harness, speed: u8) -> Harness {
        harness.engine.apply(EngineCommand::SetSpeed(speed));
        return harness;
    }

    /// How many pulses it takes to get from the first row to row `rows`.
    fn pulses_to_row(harness: &mut Harness, rows: usize) -> usize {
        let mut pulses = 0;
        while harness.engine.position.row != rows {
            harness.engine.pulse();
            pulses += 1;
        }
        return pulses;
    }

    #[test]
    fn speed_sets_how_many_pulses_a_row_lasts() {
        let mut harness = with_speed(Harness::new(vec![pattern(8, &[])]), 3);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(pulses_to_row(&mut harness, 4), 12);
    }

    #[test]
    fn speed_command_doubles_the_rows_per_beat() {
        let mut harness = Harness::new(vec![pattern(8, &[(1, 0, tempo(0x03))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(pulses_to_row(&mut harness, 1), 6);
        assert_eq!(pulses_to_row(&mut harness, 5), 12);
    }

    #[test]
    fn command_ticks_run_on_pulses() {
        let mut harness = with_speed(
            Harness::new(vec![pattern(2, &[(0, 0, delayed(note("C-4 0 40"), 0xD2))])]),
            3,
        );
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.engine.pulse();
        assert!(harness.messages().is_empty());
        harness.engine.pulse();
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOn(Channel::Ch1, 60, 0x40)]
        );
    }

    #[test]
    fn song_position_follows_the_song_speed() {
        let mut harness = with_speed(synced(vec![pattern(4, &[]), pattern(4, &[])]), 4);
        // 18 pulses: 16 for the first pattern, then 2 ticks into the second
        harness.engine.apply(EngineCommand::ExternalSongPosition(3));
        harness.engine.apply(EngineCommand::ExternalContinue);
        external_pulses(&mut harness, 0, 1);
        assert!(harness.engine.position.pattern == PatternId(1));
        assert_eq!(harness.engine.position.row, 0);
        assert_eq!(harness.engine.clock.as_ref().unwrap().tick, 2);
        external_pulses(&mut harness, 20_000, 2);
        assert_eq!(harness.engine.position.row, 1);
    }

    #[test]
    fn continuing_partway_into_a_row_leaves_its_notes_out() {
        let mut harness = with_speed(
            synced(vec![pattern(
                2,
                &[(0, 0, note("C-4 0 40")), (1, 0, note("D-4 0 40"))],
            )]),
            12,
        );
        // 6 pulses is halfway into the first row
        harness.engine.apply(EngineCommand::ExternalSongPosition(1));
        harness.engine.apply(EngineCommand::ExternalContinue);
        external_pulses(&mut harness, 0, 7);
        assert_eq!(note_velocities(&harness.messages()), vec![0x40]);
        assert_eq!(harness.engine.position.row, 1);
    }

    #[test]
    fn retrig_without_a_note_repeats_the_last_note() {
        let mut empty = Note::empty();
        empty.instrument_id = Some(0);
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(0, 0, note("C-4 1 40")), (1, 0, retriggered(empty, 2))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(note_on_ticks(&mut harness), vec![1, 3, 5]);
    }

    #[test]
    fn retrig_without_a_note_plays_the_last_note_on_its_own_instrument() {
        let mut empty = Note::empty();
        empty.instrument_id = Some(0);
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(0, 0, note("D-4 1 40")), (1, 0, retriggered(empty, 3))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        for _ in 0..3 {
            harness.command_tick();
        }
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOff(Channel::Ch2, 62, 0),
                Message::NoteOn(Channel::Ch2, 62, 0x40),
            ]
        );
    }

    #[test]
    fn retrig_without_any_note_played_yet_does_nothing() {
        let mut empty = Note::empty();
        empty.instrument_id = Some(0);
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, retriggered(empty, 1))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(note_on_ticks(&mut harness), Vec::<u32>::new());
    }

    #[test]
    fn retrigs_without_a_note_carry_on_from_the_last_hits_velocity() {
        let mut empty = Note::empty();
        empty.instrument_id = Some(0);
        let retrig = with_command_value(retriggered(empty, 2), 0x92);
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, note("C-4 0 00")),
                (1, 0, retrig),
                (2, 0, retrig),
                (3, 0, retrig),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let mut velocities = note_velocities(&harness.messages());
        for _ in 0..3 {
            harness.next_row();
            velocities.extend(note_velocities(&harness.messages()));
        }
        harness.next_row();
        velocities.extend(note_velocities(&harness.messages()));
        assert_eq!(velocities, vec![2, 4, 6, 8, 10, 12, 14, 16, 18]);
    }

    #[test]
    fn retrig_without_a_note_longer_than_the_row_hits_on_later_rows() {
        let mut empty = Note::empty();
        empty.instrument_id = Some(0);
        let retrig = with_command_value(retriggered(empty, 6), 0xA6);
        let mut harness = Harness::new(vec![pattern(
            3,
            &[(0, 0, note("C-4 0 40")), (1, 0, retrig), (2, 0, retrig)],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(note_on_ticks(&mut harness), vec![5]);
        harness.next_row();
        assert_eq!(note_on_ticks(&mut harness), vec![5]);
    }

    fn with_command_value(mut cell: Note, value: u8) -> Note {
        cell.command.value = value;
        return cell;
    }

    #[test]
    fn retrig_only_repeats_its_own_track() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, retriggered(note("C-4 0"), 0x02)),
                (0, 1, note("E-4 0")),
                (0, 2, note("G-4 1")),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        let mut note_ons = vec![];
        for _ in 1..6 {
            harness.command_tick();
            for message in harness.messages() {
                if let Message::NoteOn(channel, pitch, _) = message {
                    note_ons.push((channel, pitch));
                }
            }
        }
        assert_eq!(note_ons, vec![(Channel::Ch1, 60); 3]);
    }

    #[test]
    fn switching_pattern_while_playing_carries_on_from_the_next_row() {
        let mut harness = Harness::new(vec![
            pattern(4, &[(1, 0, note("C-4 0 40"))]),
            pattern(4, &[(2, 0, note("D-4 0 40"))]),
        ]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        harness
            .engine
            .apply(EngineCommand::SwitchPattern(PatternId(1)));
        assert_eq!(harness.engine.status.pattern(), 1);
        assert!(harness.engine.position.pattern == PatternId(0));
        harness.next_row();
        assert!(harness.engine.position.pattern == PatternId(1));
        assert_eq!(harness.engine.position.row, 2);
        assert_eq!(note_velocities(&harness.messages()), vec![0x40]);
        assert_eq!(harness.engine.mode, PlayMode::Pattern);
    }

    #[test]
    fn jumping_in_the_sequence_while_playing_starts_that_position_on_the_next_row() {
        let mut harness = synced(vec![pattern(4, &[]), pattern(4, &[]), pattern(4, &[])]);
        harness
            .engine
            .apply(EngineCommand::SetClockSource(ClockSource::Internal));
        harness.engine.apply(EngineCommand::PlaySong(0));
        harness.next_row();
        harness.engine.apply(EngineCommand::JumpToSequence(2));
        assert_eq!(harness.engine.status.sequence_index(), 2);
        assert_eq!(harness.engine.position.sequence_index, 0);
        harness.next_row();
        assert_eq!(harness.engine.position.sequence_index, 2);
        assert!(harness.engine.position.pattern == PatternId(2));
        assert_eq!(harness.engine.position.row, 0);
    }

    #[test]
    fn jumps_are_ignored_in_the_wrong_play_mode() {
        let mut harness = synced(vec![pattern(4, &[]), pattern(4, &[])]);
        harness
            .engine
            .apply(EngineCommand::SetClockSource(ClockSource::Internal));
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.engine.apply(EngineCommand::JumpToSequence(1));
        harness.next_row();
        assert!(harness.engine.position.pattern == PatternId(0));
        harness.engine.apply(EngineCommand::Stop);
        harness
            .engine
            .apply(EngineCommand::SwitchPattern(PatternId(1)));
        assert!(harness.engine.pending_jump.is_none());
    }

    #[test]
    fn retrig_note_replays_every_interval_in_its_row() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(0, 0, extended(note("C-4 0 40"), 0x92))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(note_on_ticks(&mut harness), vec![0, 2, 4]);
    }

    #[test]
    fn retrig_note_without_a_note_repeats_the_last_one() {
        let mut empty = Note::empty();
        empty.instrument_id = Some(0);
        let mut harness = Harness::new(vec![pattern(
            3,
            &[
                (0, 0, note("C-4 0 40")),
                (1, 0, extended(empty, 0x93)),
                (2, 0, extended(empty, 0x90)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.next_row();
        assert_eq!(note_on_ticks(&mut harness), vec![3]);
        harness.next_row();
        assert_eq!(note_on_ticks(&mut harness), vec![0]);
    }

    #[test]
    fn mod_wheel_then_cc_slide_glides_the_mod_wheel() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::ModWheel, 0x00, 0)),
                (1, 0, command(MidiCommand::CCSlide, 0x00, 0)),
                (3, 0, command(MidiCommand::ChangeCC, 0xFF, 0)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let mut messages = harness.messages();
        for _ in 0..3 {
            harness.next_row();
            messages.extend(harness.messages());
        }
        assert!(
            messages
                .iter()
                .filter(|m| matches!(m, Message::ControlChange(..)))
                .all(|m| matches!(m, Message::ControlChange(Channel::Ch1, 1, _)))
        );
        assert_eq!(cc_values(&messages).last(), Some(&127));
        assert!(cc_values(&messages).len() > 3);
    }

    #[test]
    fn a_silent_clock_input_stops_playback_after_two_beats() {
        let mut harness = synced(vec![pattern(4, &[(0, 0, note("C-4 0 40"))])]);
        harness.engine.apply(EngineCommand::ExternalStart);
        external_pulses(&mut harness, 0, 3);
        harness.engine.advance_clock();
        assert_eq!(harness.engine.mode, PlayMode::Song);
        harness.engine.last_external_pulse_at = Some(Instant::now() - Duration::from_secs(5));
        harness.messages();
        harness.engine.advance_clock();
        assert_eq!(harness.engine.mode, PlayMode::Paused);
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOff(Channel::Ch1, 60, 0))
        );
        assert!(harness.engine.resume.is_some());
    }

    #[test]
    fn panic_stops_and_silences_every_channel() {
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, note("C-4 0 40"))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.engine.apply(EngineCommand::Panic);
        assert_eq!(harness.engine.mode, PlayMode::Paused);
        let messages = harness.messages();
        assert!(messages.contains(&Message::NoteOff(Channel::Ch1, 60, 0)));
        for channel in [Channel::Ch1, Channel::Ch16] {
            assert!(messages.contains(&Message::AllNotesOff(channel)));
            assert!(messages.contains(&Message::AllSoundOff(channel)));
            assert!(messages.contains(&Message::ResetAllControllers(channel)));
        }
    }

    #[test]
    fn panic_works_while_stopped() {
        let mut harness = Harness::new(vec![pattern(2, &[])]);
        harness.engine.apply(EngineCommand::PlayNote {
            track: 0,
            channel: 2,
            pitch: 64,
            velocity: 100,
        });
        harness.messages();
        harness.engine.apply(EngineCommand::Panic);
        let messages = harness.messages();
        assert!(messages.contains(&Message::NoteOff(Channel::Ch3, 64, 0)));
        assert!(messages.contains(&Message::AllNotesOff(Channel::Ch3)));
    }

    /// What an `OctaveUp` was given: the timing of each tick and of each processed note on.
    #[derive(Default)]
    struct Seen {
        ticks: Vec<u32>,
        notes: Vec<Option<Timing>>,
    }

    /// Moves notes up an octave, records its timings and plays a note when it's reset.
    struct OctaveUp {
        seen: Arc<Mutex<Seen>>,
    }
    impl MidiEffect for OctaveUp {
        fn params(&self) -> &'static [Param] {
            return &[];
        }
        fn param(&self, _index: usize) -> u8 {
            return 0;
        }
        fn set_param(&mut self, _index: usize, _value: u8) {}
        fn process(&mut self, message: Message, timing: Option<Timing>, out: &mut Vec<Message>) {
            if matches!(message, Message::NoteOn(..)) {
                self.seen.lock().unwrap().notes.push(timing);
            }
            out.push(match message {
                Message::NoteOn(c, p, v) => Message::NoteOn(c, p + 12, v),
                Message::NoteOff(c, p, v) => Message::NoteOff(c, p + 12, v),
                message => message,
            });
        }
        fn tick(&mut self, timing: Timing, _out: &mut Vec<Message>) {
            self.seen.lock().unwrap().ticks.push(timing.pulse);
        }
        fn reset(&mut self, out: &mut Vec<Message>) {
            out.push(Message::NoteOff(Channel::Ch3, 0, 0));
        }
    }

    /// Puts an `OctaveUp` on channel 3 and returns what it sees.
    fn octave_up_on_channel_3(harness: &mut Harness) -> Arc<Mutex<Seen>> {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let mut chain = MidiEffectChain::new();
        chain.push(Box::new(OctaveUp { seen: seen.clone() }));
        harness
            .engine
            .apply(EngineCommand::SetEffectChain { channel: 2, chain });
        return seen;
    }

    #[test]
    fn effects_change_notes_on_their_instruments_channel() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(0, 0, note("C-4 2 40")), (0, 1, note("C-4 1 40"))],
        )]);
        octave_up_on_channel_3(&mut harness);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let messages = harness.messages();
        assert!(messages.contains(&Message::NoteOn(Channel::Ch3, 72, 0x40)));
        assert!(messages.contains(&Message::NoteOn(Channel::Ch2, 60, 0x40)));
    }

    #[test]
    fn effects_change_live_notes() {
        let mut harness = Harness::new(vec![pattern(2, &[])]);
        octave_up_on_channel_3(&mut harness);
        harness.engine.apply(EngineCommand::PlayNote {
            track: 0,
            channel: 2,
            pitch: 64,
            velocity: 100,
        });
        harness.engine.apply(EngineCommand::ReleaseNote(0));
        assert_eq!(
            harness.messages(),
            vec![
                Message::NoteOn(Channel::Ch3, 76, 100),
                Message::NoteOff(Channel::Ch3, 76, 0),
            ]
        );
    }

    #[test]
    fn effects_tick_on_every_pulse() {
        let mut harness = Harness::new(vec![pattern(4, &[])]);
        let seen = octave_up_on_channel_3(&mut harness);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        let ticks = harness.engine.ticks_per_line() as u32;
        assert_eq!(
            seen.lock().unwrap().ticks,
            (0..=ticks).collect::<Vec<u32>>()
        );
    }

    #[test]
    fn effect_pulses_restart_with_the_pattern() {
        let mut harness = Harness::new(vec![pattern(2, &[])]);
        let seen = octave_up_on_channel_3(&mut harness);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.next_row();
        let ticks = harness.engine.ticks_per_line() as u32;
        let mut expected: Vec<u32> = (0..ticks * 2).collect();
        expected.push(0);
        assert_eq!(seen.lock().unwrap().ticks, expected);
    }

    #[test]
    fn effect_pulses_keep_counting_through_speed_changes() {
        let mut slow = note("C-4 2 40");
        slow.command = Command::new(CommandKind::Playback(PlaybackCommand::SetTempo), 3);
        let mut harness = Harness::new(vec![pattern(4, &[(1, 0, slow), (2, 0, note("C-4 2 40"))])]);
        let seen = octave_up_on_channel_3(&mut harness);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.next_row();
        let notes = &seen.lock().unwrap().notes;
        assert_eq!(
            *notes,
            vec![
                Some(Timing::new(DEFAULT_SPEED as u32)),
                Some(Timing::new(DEFAULT_SPEED as u32 + 3)),
            ]
        );
    }

    #[test]
    fn continuing_mid_pattern_counts_pulses_from_its_first_row() {
        let mut harness = Harness::new(vec![pattern(4, &[])]);
        harness
            .engine
            .apply(EngineCommand::SetSequence(vec![SequenceRow {
                pattern_id: PatternId(0),
                repeats: 1,
            }]));
        harness
            .engine
            .apply(EngineCommand::SetClockSource(ClockSource::External));
        let seen = octave_up_on_channel_3(&mut harness);
        harness.engine.apply(EngineCommand::ExternalSongPosition(2));
        harness.engine.apply(EngineCommand::ExternalContinue);
        external_pulses(&mut harness, 0, 1);
        assert_eq!(seen.lock().unwrap().ticks.first(), Some(&12));
    }

    #[test]
    fn live_notes_have_no_timing_while_stopped() {
        let mut harness = Harness::new(vec![pattern(2, &[])]);
        let seen = octave_up_on_channel_3(&mut harness);
        harness.engine.apply(EngineCommand::PlayNote {
            track: 0,
            channel: 2,
            pitch: 64,
            velocity: 100,
        });
        assert_eq!(seen.lock().unwrap().notes, vec![None]);
    }

    #[test]
    fn stopping_resets_effects_without_running_their_releases_through_them_again() {
        let mut harness = Harness::new(vec![pattern(4, &[])]);
        octave_up_on_channel_3(&mut harness);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.engine.apply(EngineCommand::Stop);
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOff(Channel::Ch3, 0, 0))
        );
    }

    #[test]
    fn set_effect_param_changes_the_instruments_effect() {
        let mut harness = Harness::new(vec![pattern(2, &[])]);
        let mut chain = MidiEffectChain::new();
        chain.push(create_effect(&default_settings(BuiltinEffect::Eq)));
        harness
            .engine
            .apply(EngineCommand::SetEffectChain { channel: 2, chain });
        harness.engine.apply(EngineCommand::SetEffectParam {
            channel: 2,
            effect: 0,
            param: eq::MID_VELOCITY,
            value: -0x40i8 as u8,
        });
        harness.engine.apply(EngineCommand::PlayNote {
            track: 0,
            channel: 2,
            pitch: 60,
            velocity: 100,
        });
        let eq = harness.engine.effect_chains[2].get(0).unwrap();
        assert_eq!(eq.param(eq::MID_VELOCITY), -0x40i8 as u8);
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOn(Channel::Ch3, 60, 50)]
        );
    }

    #[test]
    fn replacing_a_chain_resets_the_old_one() {
        let mut harness = Harness::new(vec![pattern(2, &[])]);
        octave_up_on_channel_3(&mut harness);
        harness.engine.apply(EngineCommand::SetEffectChain {
            channel: 2,
            chain: MidiEffectChain::new(),
        });
        assert_eq!(
            harness.messages(),
            vec![Message::NoteOff(Channel::Ch3, 0, 0)]
        );
    }

    /// Notes on channel 3 in `messages`.
    fn channel_3_notes(messages: Vec<Message>) -> Vec<Message> {
        return messages
            .into_iter()
            .filter(|message| {
                matches!(
                    message,
                    Message::NoteOn(Channel::Ch3, ..) | Message::NoteOff(Channel::Ch3, ..)
                )
            })
            .collect();
    }

    /// Puts an arp of steps 0 and 7, a step every `rate` ticks, on channel 3.
    fn arp_on_channel_3(harness: &mut Harness, rate: u8) {
        let mut settings = default_settings(BuiltinEffect::Arp);
        settings.values[1] = 7;
        settings.values[arp::LENGTH_PARAM] = 2;
        settings.values[arp::RATE_PARAM] = rate;
        let mut chain = MidiEffectChain::new();
        chain.push(create_effect(&settings));
        harness
            .engine
            .apply(EngineCommand::SetEffectChain { channel: 2, chain });
    }

    #[test]
    fn an_arp_in_step_with_a_looping_pattern_plays_its_root_once_as_it_loops() {
        let mut harness = Harness::new(vec![pattern(0x20, &[(0, 0, note("C-4 2 40"))])]);
        arp_on_channel_3(&mut harness, DEFAULT_SPEED);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        for _ in 0..0x1F {
            harness.next_row();
        }
        for _ in 1..DEFAULT_SPEED {
            harness.engine.pulse();
        }
        harness.messages();
        harness.engine.pulse();
        assert_eq!(harness.engine.position.row, 0);
        assert_eq!(
            channel_3_notes(harness.messages()),
            vec![
                Message::NoteOff(Channel::Ch3, 67, 0),
                Message::NoteOn(Channel::Ch3, 60, 0x40),
            ]
        );
    }

    #[test]
    fn an_arp_steps_between_rows_while_its_root_is_held() {
        let mut harness = Harness::new(vec![pattern(4, &[(0, 0, note("C-4 2 40"))])]);
        arp_on_channel_3(&mut harness, 2);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let mut notes = channel_3_notes(harness.messages());
        harness.next_row();
        notes.extend(channel_3_notes(harness.messages()));
        assert_eq!(
            notes,
            vec![
                Message::NoteOn(Channel::Ch3, 60, 0x40),
                Message::NoteOff(Channel::Ch3, 60, 0),
                Message::NoteOn(Channel::Ch3, 67, 0x40),
                Message::NoteOff(Channel::Ch3, 67, 0),
                Message::NoteOn(Channel::Ch3, 60, 0x40),
                Message::NoteOff(Channel::Ch3, 60, 0),
                Message::NoteOn(Channel::Ch3, 67, 0x40),
            ]
        );
    }

    #[test]
    fn stopping_releases_what_an_arp_has_sounding() {
        let mut harness = Harness::new(vec![pattern(4, &[(0, 0, note("C-4 2 40"))])]);
        arp_on_channel_3(&mut harness, 2);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.engine.pulse();
        harness.engine.pulse();
        harness.messages();
        harness.engine.apply(EngineCommand::Stop);
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOff(Channel::Ch3, 67, 0))
        );
    }

    /// Every note on and off on channel 3 is for a pitch that's off and on, and once stopped
    /// nothing is left sounding.
    fn assert_channel_3_notes_pair_up(notes: &[Message]) {
        let mut sounding = std::collections::HashSet::new();
        for (index, message) in notes.iter().enumerate() {
            match *message {
                Message::NoteOn(_, pitch, _) => {
                    assert!(
                        sounding.insert(pitch),
                        "{pitch} played while on, at {index}: {notes:?}"
                    )
                }
                Message::NoteOff(_, pitch, _) => {
                    assert!(
                        sounding.remove(&pitch),
                        "{pitch} released while off, at {index}: {notes:?}"
                    )
                }
                _ => {}
            }
        }
        assert!(sounding.is_empty(), "{sounding:?} left sounding: {notes:?}");
    }

    #[test]
    fn an_echo_on_a_looping_pattern_releases_every_note() {
        let mut harness = Harness::new(vec![pattern(0x20, &[(0, 0, note("C-4 2 40"))])]);
        let mut settings = default_settings(BuiltinEffect::Echo);
        settings.values[echo::FEEDBACK_PARAM] = 0xF0;
        let mut chain = MidiEffectChain::new();
        chain.push(create_effect(&settings));
        harness
            .engine
            .apply(EngineCommand::SetEffectChain { channel: 2, chain });
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        for _ in 0..0x20 * 4 {
            harness.next_row();
        }
        harness.engine.apply(EngineCommand::Stop);
        let notes = channel_3_notes(harness.messages());
        let offs = notes
            .iter()
            .filter(|message| matches!(message, Message::NoteOff(..)))
            .count();
        assert!(offs > 4, "{notes:?}");
        assert_channel_3_notes_pair_up(&notes);
    }

    #[test]
    fn a_cc_command_modulates_a_mapped_param_without_reaching_the_synth() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 0, command(MidiCommand::SetCC, 20, 2)),
                (1, 0, command(MidiCommand::ChangeCC, 0xFF, 2)),
                (2, 0, command(MidiCommand::SetCC, 21, 2)),
                (3, 0, command(MidiCommand::ChangeCC, 0x10, 2)),
            ],
        )]);
        let mut settings = default_settings(BuiltinEffect::Echo);
        settings.param_ccs = vec![None, Some(20)];
        harness.engine.apply(EngineCommand::SetEffectChain {
            channel: 2,
            chain: create_chain(&[settings]),
        });
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        for _ in 0..3 {
            harness.next_row();
        }
        let echo = harness.engine.effect_chains[2].get(0).unwrap();
        assert_eq!(echo.param(echo::FEEDBACK_PARAM), 0xFF);
        let ccs: Vec<Message> = harness
            .messages()
            .into_iter()
            .filter(|message| matches!(message, Message::ControlChange(..)))
            .collect();
        assert_eq!(ccs, vec![Message::ControlChange(Channel::Ch3, 21, 8)]);
        harness.engine.apply(EngineCommand::Stop);
        let echo = harness.engine.effect_chains[2].get(0).unwrap();
        assert_eq!(echo.param(echo::FEEDBACK_PARAM), 0x80);
    }
    fn playback(mut cell: Note, command: PlaybackCommand, value: u8) -> Note {
        cell.command = Command::new(CommandKind::Playback(command), value);
        return cell;
    }

    fn sequence(patterns: &[u8]) -> EngineCommand {
        return EngineCommand::SetSequence(
            patterns
                .iter()
                .map(|&id| SequenceRow {
                    pattern_id: PatternId(id),
                    repeats: 1,
                })
                .collect(),
        );
    }

    fn rows_played(harness: &mut Harness, rows: usize) -> Vec<(u8, usize)> {
        let mut played = vec![];
        for _ in 0..rows {
            harness.next_row();
            played.push((
                harness.engine.position.pattern.0,
                harness.engine.position.row,
            ));
        }
        return played;
    }

    #[test]
    fn block_loop_plays_its_rows_on_repeat() {
        let mut harness = Harness::new(vec![pattern(8, &[(2, 0, note("C-4 0 7F"))])]);
        harness.engine.apply(EngineCommand::PlayBlock {
            pattern: PatternId(0),
            first_row: 2,
            last_row: 4,
        });
        assert_eq!(harness.engine.mode, PlayMode::Block);
        assert_eq!(harness.engine.position.row, 2);
        assert_eq!(
            rows_played(&mut harness, 4),
            vec![(0, 3), (0, 4), (0, 2), (0, 3)]
        );
    }

    #[test]
    fn position_jump_plays_that_sequence_position_next() {
        let mut harness = Harness::new(vec![
            pattern(
                4,
                &[(
                    1,
                    0,
                    playback(Note::empty(), PlaybackCommand::PositionJump, 2),
                )],
            ),
            pattern(4, &[]),
            pattern(4, &[]),
        ]);
        harness.engine.apply(sequence(&[0, 1, 2]));
        harness.engine.apply(EngineCommand::PlaySong(0));
        assert_eq!(rows_played(&mut harness, 2), vec![(0, 1), (2, 0)]);
        assert_eq!(harness.engine.position.sequence_index, 2);
    }

    #[test]
    fn pattern_break_carries_on_at_its_row_of_the_next_position() {
        let mut harness = Harness::new(vec![
            pattern(
                4,
                &[(
                    0,
                    0,
                    playback(Note::empty(), PlaybackCommand::PatternBreak, 2),
                )],
            ),
            pattern(4, &[]),
        ]);
        harness.engine.apply(sequence(&[0, 1]));
        harness.engine.apply(EngineCommand::PlaySong(0));
        assert_eq!(rows_played(&mut harness, 2), vec![(1, 2), (1, 3)]);
    }

    #[test]
    fn jump_and_break_on_one_row_go_to_that_row_of_that_position() {
        let mut harness = Harness::new(vec![
            pattern(
                4,
                &[
                    (
                        0,
                        0,
                        playback(Note::empty(), PlaybackCommand::PositionJump, 2),
                    ),
                    (
                        0,
                        1,
                        playback(Note::empty(), PlaybackCommand::PatternBreak, 3),
                    ),
                ],
            ),
            pattern(4, &[]),
            pattern(4, &[]),
        ]);
        harness.engine.apply(sequence(&[0, 1, 2]));
        harness.engine.apply(EngineCommand::PlaySong(0));
        assert_eq!(rows_played(&mut harness, 1), vec![(2, 3)]);
    }

    #[test]
    fn pattern_break_past_the_end_starts_the_pattern_from_the_top() {
        let mut harness = Harness::new(vec![
            pattern(
                4,
                &[(
                    0,
                    0,
                    playback(Note::empty(), PlaybackCommand::PatternBreak, 9),
                )],
            ),
            pattern(4, &[]),
        ]);
        harness.engine.apply(sequence(&[0, 1]));
        harness.engine.apply(EngineCommand::PlaySong(0));
        assert_eq!(rows_played(&mut harness, 1), vec![(1, 0)]);
    }

    #[test]
    fn pattern_break_in_a_playing_pattern_stays_in_it() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(
                0,
                0,
                playback(Note::empty(), PlaybackCommand::PatternBreak, 3),
            )],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(rows_played(&mut harness, 2), vec![(0, 3), (0, 0)]);
    }

    #[test]
    fn block_loop_ignores_jumps_and_breaks() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(
                1,
                0,
                playback(Note::empty(), PlaybackCommand::PatternBreak, 3),
            )],
        )]);
        harness.engine.apply(EngineCommand::PlayBlock {
            pattern: PatternId(0),
            first_row: 0,
            last_row: 1,
        });
        assert_eq!(rows_played(&mut harness, 2), vec![(0, 1), (0, 0)]);
    }

    #[test]
    fn pattern_delay_holds_the_row_without_replaying_its_note() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(0, 0, extended(note("C-4 0 7F"), 0xE2))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        assert_eq!(rows_played(&mut harness, 3), vec![(0, 0), (0, 0), (0, 1)]);
        assert!(note_velocities(&harness.messages()).is_empty());
    }

    #[test]
    fn stop_command_stops_playback_after_its_row() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(1, 0, extended(note("C-4 0 7F"), 0xF0))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        assert_eq!(harness.engine.mode, PlayMode::Pattern);
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOn(Channel::Ch1, 60, 0x7F))
        );
        harness.next_row();
        assert_eq!(harness.engine.mode, PlayMode::Paused);
        assert!(harness.messages().contains(&Message::Stop));
    }

    #[test]
    fn global_velocity_command_scales_notes_until_playback_restarts() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (
                    0,
                    0,
                    playback(Note::empty(), PlaybackCommand::SetGlobalVelocity, 0x80),
                ),
                (1, 0, note("C-4 0 7E")),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![64]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![64]);
        harness.engine.apply(EngineCommand::Stop);
        assert_eq!(harness.engine.voices.global_velocity(), u8::MAX);
    }

    #[test]
    fn global_velocity_slide_moves_every_tick_after_the_first() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[(
                0,
                0,
                playback(Note::empty(), PlaybackCommand::GlobalVelocitySlide, 0x02),
            )],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        // 5 ticks of 2 * 4 down from FF
        assert_eq!(harness.engine.voices.global_velocity(), 0xFF - 5 * 8);
        harness.next_row();
        assert_eq!(harness.engine.voices.global_velocity(), 0xFF - 5 * 8);
    }

    #[test]
    fn track_velocity_scales_only_its_track() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (
                    0,
                    0,
                    playback(Note::empty(), PlaybackCommand::SetTrackVelocity, 0x80),
                ),
                (1, 0, note("C-4 0 7E")),
                (1, 1, note("D-4 1 7E")),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![64, 0x7E]);
    }

    #[test]
    fn quantized_position_is_the_closest_row() {
        let mut harness = Harness::new(vec![pattern(4, &[])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let status = harness.engine.status.clone();
        assert_eq!(status.record_position(), (0, 0));
        for _ in 0..2 {
            harness.engine.pulse();
        }
        assert_eq!(status.record_position(), (0, 0));
        harness.engine.pulse();
        assert_eq!(status.record_position(), (0, 1));
    }
    fn metronome(mode: MetronomeMode) -> Metronome {
        let mut metronome = Metronome::new();
        metronome.mode = mode;
        metronome.beats_per_bar = 2;
        return metronome;
    }

    fn clicks(messages: &[Message]) -> Vec<u8> {
        return messages
            .iter()
            .filter_map(|m| match m {
                Message::NoteOn(Channel::Ch10, pitch, _) => Some(*pitch),
                _ => None,
            })
            .collect();
    }

    #[test]
    fn metronome_clicks_every_beat_with_an_accent_on_each_bar() {
        let mut harness = Harness::new(vec![pattern(16, &[])]);
        harness.engine.apply(EngineCommand::SetMetronome(metronome(
            MetronomeMode::Always,
        )));
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let mut messages = harness.messages();
        for _ in 0..12 {
            harness.next_row();
            messages.extend(harness.messages());
        }
        let (accent, beat) = (Metronome::new().accent_note, Metronome::new().beat_note);
        assert_eq!(clicks(&messages), vec![accent, beat, accent, beat]);
        assert!(messages.contains(&Message::NoteOff(Channel::Ch10, accent, 0)));
    }

    #[test]
    fn metronome_while_recording_only_clicks_in_record_mode() {
        let mut harness = Harness::new(vec![pattern(4, &[])]);
        harness.engine.apply(EngineCommand::SetMetronome(metronome(
            MetronomeMode::Recording,
        )));
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert!(clicks(&harness.messages()).is_empty());
        harness.engine.apply(EngineCommand::SetRecording(true));
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert_eq!(clicks(&harness.messages()).len(), 1);
    }

    #[test]
    fn stopping_releases_a_sounding_click() {
        let mut harness = Harness::new(vec![pattern(4, &[])]);
        harness.engine.apply(EngineCommand::SetMetronome(metronome(
            MetronomeMode::Always,
        )));
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        harness.engine.apply(EngineCommand::Stop);
        let accent = Metronome::new().accent_note;
        assert!(
            harness
                .messages()
                .contains(&Message::NoteOff(Channel::Ch10, accent, 0))
        );
    }

    #[test]
    fn ending_a_block_loop_plays_on_through_the_pattern() {
        let mut harness = Harness::new(vec![pattern(4, &[])]);
        harness.engine.apply(EngineCommand::PlayBlock {
            pattern: PatternId(0),
            first_row: 0,
            last_row: 1,
        });
        harness.next_row();
        harness.engine.apply(EngineCommand::EndBlockLoop);
        assert_eq!(harness.engine.mode, PlayMode::Pattern);
        assert_eq!(rows_played(&mut harness, 3), vec![(0, 2), (0, 3), (0, 0)]);
    }

    #[test]
    fn a_note_recorded_ahead_isnt_played_again_on_that_pass() {
        let mut harness = Harness::new(vec![pattern(2, &[(1, 0, note("C-4 0 7F"))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        for _ in 0..3 {
            harness.engine.pulse();
        }
        harness.engine.apply(EngineCommand::SkipRecordedNote {
            pattern: PatternId(0),
            row: 1,
            track: 0,
        });
        harness.messages();
        harness.next_row();
        assert!(note_velocities(&harness.messages()).is_empty());
        harness.next_row();
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![0x7F]);
    }

    #[test]
    fn a_note_recorded_into_the_playing_row_isnt_skipped_later() {
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, note("C-4 0 7F"))])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.engine.apply(EngineCommand::SkipRecordedNote {
            pattern: PatternId(0),
            row: 0,
            track: 0,
        });
        harness.messages();
        harness.next_row();
        harness.next_row();
        assert_eq!(note_velocities(&harness.messages()), vec![0x7F]);
    }

    #[test]
    fn a_note_recorded_ahead_in_a_one_row_loop_isnt_played_twice() {
        let mut harness = Harness::new(vec![pattern(4, &[(2, 0, note("C-4 0 7F"))])]);
        harness.engine.apply(EngineCommand::PlayBlock {
            pattern: PatternId(0),
            first_row: 2,
            last_row: 2,
        });
        for _ in 0..4 {
            harness.engine.pulse();
        }
        harness.engine.apply(EngineCommand::SkipRecordedNote {
            pattern: PatternId(0),
            row: 2,
            track: 0,
        });
        harness.messages();
        harness.next_row();
        assert!(note_velocities(&harness.messages()).is_empty());
    }

    #[test]
    fn an_early_note_after_a_delayed_row_starts_just_before_it() {
        let mut harness = Harness::new(vec![pattern(
            4,
            &[
                (0, 1, extended(Note::empty(), 0xE1)),
                (1, 0, extended(note("C-4 0 7F"), 0x82)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.messages();
        assert!(note_on_ticks(&mut harness).is_empty());
        harness.engine.pulse();
        assert_eq!(note_on_ticks(&mut harness), vec![4]);
    }

    fn bends(messages: &[Message]) -> Vec<u16> {
        return messages
            .iter()
            .filter_map(|m| match m {
                Message::PitchBend(_, bend) => Some(*bend),
                _ => None,
            })
            .collect();
    }

    #[test]
    fn portamento_bends_every_tick_and_the_next_note_starts_unbent() {
        let porta = MidiCommand::PortaUp;
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, with_command(note("C-4 1 --"), porta, 0x10)),
                (1, 0, note("D-4 1 --")),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        assert!(bends(&harness.messages()).is_empty());
        harness.command_tick();
        harness.command_tick();
        // a semitone a tick, out of the default 12 semitone range
        assert_eq!(bends(&harness.messages()), vec![8874, 9557]);
        harness.next_row();
        let messages = harness.messages();
        assert_eq!(bends(&messages).last(), Some(&BEND_CENTER));
        let bend = messages
            .iter()
            .position(|m| matches!(m, Message::PitchBend(..)));
        let note_on = messages
            .iter()
            .position(|m| matches!(m, Message::NoteOn(..)));
        assert!(bend < note_on, "{messages:?}");
    }

    #[test]
    fn a_zero_command_with_a_value_plays_an_arpeggio() {
        let mut cell = note("C-4 1 --");
        cell.command = Command::new(CommandKind::None, 0x47);
        let mut harness = Harness::new(vec![pattern(2, &[(0, 0, cell)])]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        for _ in 0..3 {
            harness.command_tick();
        }
        // up 4 and 7 semitones, then back to the note
        assert_eq!(bends(&harness.messages()), vec![10922, 12970, BEND_CENTER]);
        harness.next_row();
        assert_eq!(bends(&harness.messages()).last(), Some(&BEND_CENTER));
    }

    #[test]
    fn tone_portamento_bends_to_the_note_without_playing_it() {
        let porta = MidiCommand::TonePorta;
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (0, 0, note("C-4 1 --")),
                (1, 0, with_command(note("D-4 1 --"), porta, 0x20)),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        harness.next_row();
        harness.messages();
        for _ in 0..3 {
            harness.command_tick();
        }
        let messages = harness.messages();
        assert!(note_velocities(&messages).is_empty(), "{messages:?}");
        assert_eq!(bends(&messages), vec![9557]);
    }

    #[test]
    fn pattern_loop_plays_its_rows_again() {
        let loop_at = |value| playback(Note::empty(), PlaybackCommand::Extended, value);
        let mut harness = Harness::new(vec![pattern(
            4,
            &[(1, 0, loop_at(0x60)), (2, 0, loop_at(0x62))],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let rows: Vec<usize> = rows_played(&mut harness, 7)
            .into_iter()
            .map(|(_, row)| row)
            .collect();
        assert_eq!(rows, vec![1, 2, 1, 2, 1, 2, 3]);
    }

    #[test]
    fn a_chord_plays_the_note_and_its_intervals_together() {
        let mut harness = Harness::new(vec![pattern(
            2,
            &[
                (
                    0,
                    0,
                    playback(note("C-4 1 --"), PlaybackCommand::Chord, 0x47),
                ),
                (1, 0, note("=== 1 --")),
            ],
        )]);
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let pitches: Vec<u8> = harness
            .messages()
            .iter()
            .filter_map(|m| match m {
                Message::NoteOn(_, pitch, _) => Some(*pitch),
                _ => None,
            })
            .collect();
        assert_eq!(pitches, vec![60, 64, 67]);
        harness.next_row();
        let offs = harness
            .messages()
            .iter()
            .filter(|m| matches!(m, Message::NoteOff(..)))
            .count();
        assert_eq!(offs, 3);
    }

    #[test]
    fn patches_go_out_when_they_change_and_when_playback_starts() {
        let mut harness = Harness::new(vec![pattern(1, &[])]);
        let patch = Patch {
            bank_msb: Some(2),
            bank_lsb: None,
            program: Some(5),
        };
        let sent = vec![
            Message::ControlChange(Channel::Ch3, 0, 2),
            Message::ProgramChange(Channel::Ch3, 5),
        ];
        harness
            .engine
            .apply(EngineCommand::SetPatch { channel: 2, patch });
        assert_eq!(harness.messages(), sent);
        harness
            .engine
            .apply(EngineCommand::SetPatch { channel: 2, patch });
        assert!(harness.messages().is_empty());
        harness
            .engine
            .apply(EngineCommand::PlayPattern(PatternId(0)));
        let messages = harness.messages();
        let start = messages.iter().position(|m| *m == sent[0]).unwrap();
        assert_eq!(messages[start..start + 2], sent);
    }

    #[test]
    fn rendering_plays_the_song_once_with_its_tempo_changes() {
        let mut project = Project::empty();
        let bpm = playback(Note::empty(), PlaybackCommand::SetTempo, 0x8C);
        let cells = [
            (0, 1, note("C-4 2 40")),
            (1, 0, bpm),
            (2, 1, note("=== 2 --")),
        ];
        let first = project
            .patterns
            .get_pattern_by_id_mut(PatternId(0))
            .unwrap();
        first.set_length(4);
        for (row, track, cell) in cells {
            first.set_event(row, track, cell);
        }
        let song = render_song(&project);
        assert_eq!(
            song.messages[2],
            vec![
                (0, Message::NoteOn(Channel::Ch3, 60, 0x40)),
                (12, Message::NoteOff(Channel::Ch3, 60, 0)),
            ]
        );
        assert!(
            song.messages
                .iter()
                .enumerate()
                .all(|(channel, messages)| { channel == 2 || messages.is_empty() })
        );
        assert_eq!(song.tempos, vec![(0, DEFAULT_BPM), (6, 0x8C)]);
    }

    #[test]
    fn rendering_ends_where_the_song_does_and_releases_its_notes() {
        let mut project = Project::empty();
        let first = project
            .patterns
            .get_pattern_by_id_mut(PatternId(0))
            .unwrap();
        first.set_length(2);
        first.set_event(1, 0, note("D-4 1 --"));
        let song = render_song(&project);
        assert_eq!(
            song.messages[1],
            vec![
                (6, Message::NoteOn(Channel::Ch2, 62, VELOCITY_MAX)),
                (12, Message::NoteOff(Channel::Ch2, 62, 0)),
            ]
        );
    }

    #[test]
    fn rendering_counts_a_delayed_last_row_in_full() {
        let mut project = Project::empty();
        let delay = playback(note("C-4 1 --"), PlaybackCommand::Extended, 0xE1);
        let first = project
            .patterns
            .get_pattern_by_id_mut(PatternId(0))
            .unwrap();
        first.set_length(2);
        first.set_event(1, 0, delay);
        let song = render_song(&project);
        // row 1 lasts two rows, so the song is 3 rows of 6 pulses
        assert_eq!(
            song.messages[1].last(),
            Some(&(18, Message::NoteOff(Channel::Ch2, 60, 0)))
        );
    }
}
