// SPDX-License-Identifier: GPL-3.0-or-later
//! `CmdSetMediaSource` policy: the FM/AM tuner, the CD drive and the AUX jack as entertainment source
//! underneath calls, voice and navigation prompts, driven through `MzdCoreEngine` against a small
//! model of the amplifier and the drive.

use mzd_protocol::{
    AckStatus, AudioStream, HalCommand, MediaSource, MzdFlags, RadioBand, GUEST_CAP_REVERSE_RENDER,
};
use mzd_protocol::{
    DiscCommand, DiscDrive, DiscFault, DiscKind, DiscPlayback, DiscRepeat, DiscShuffle, HalEvent,
};
use mzd_protocol::{
    HdRadioCommand, HdRadioState, HdRadioStatus, VehicleRegion, GUEST_CAP_HD_RADIO,
};
use mzd_protocol::{RadioSearch, RadioSearchCommand, RadioSearchState, GUEST_CAP_RADIO_SEARCH};
use mzdd_core::audio::{
    AUDIO_SRC_AM, AUDIO_SRC_BTHF, AUDIO_SRC_CMUMEDIA, AUDIO_SRC_FM, AUDIO_SRC_NONE,
    AUDIO_SRC_RINGTONE_PROMPT, MUTE_TYPE_EVENT, MUTE_TYPE_SOFT,
};
use mzdd_core::audio::{AUDIO_SRC_AUX, AUDIO_SRC_CD};
use mzdd_core::aux_jack::AUX_GONE_MS;
use mzdd_core::bus::{AmpStatus2Snapshot, HwBusCommand, HwBusEvent, SoundSelectStatusSnapshot};
use mzdd_core::bus::{TauStatusSnapshot, TAU_CONNECT_CONNECTED, TAU_CONNECT_STANDBY};
use mzdd_core::disc::{DiscReport, DiscRequest, DiscStatus};
use mzdd_core::engine::{EngineConfig, EngineStepOutput, MzdCoreEngine};
use mzdd_core::hd_radio::{HdRadioReport, HdRadioRequest, HdReception, HdText};
use mzdd_core::radio_search::{ListedStation, RadioSearchRequest, TunerMode};
use mzdd_core::reverse::DualSourceReverse;
use std::sync::Arc;

const GUEST: u64 = 7;
const TOOL: u64 = 8;
/// Longer than every retry of a source change (`4.2 s`) and every wake settle window.
const SETTLE_MS: u64 = 7_000;

const MUTE: HwBusCommand = event_mute(true);
const UNMUTE: HwBusCommand = event_mute(false);

const fn event_mute(muted: bool) -> HwBusCommand {
    HwBusCommand::TauMute {
        muted,
        mute_type: MUTE_TYPE_EVENT,
    }
}

const fn select(new_src: u8, old_src: u8) -> HwBusCommand {
    HwBusCommand::TauSourceSelect { new_src, old_src }
}

const fn tune(band: RadioBand, freq_khz: u32) -> HwBusCommand {
    HwBusCommand::RadioDirectTune {
        band,
        freq_khz,
        hd_channel: 1,
    }
}

const fn tune_hd(freq_khz: u32, hd_channel: u8) -> HwBusCommand {
    HwBusCommand::RadioDirectTune {
        band: RadioBand::Fm,
        freq_khz,
        hd_channel,
    }
}

/// The tuner says where it is, and whether it stays there or is seeking.
const fn at_channel(band: RadioBand, channel: u16, settled: bool) -> HwBusEvent {
    HwBusEvent::TunerChannel {
        band,
        channel,
        mode: if settled {
            TunerMode::Settled
        } else {
            TunerMode::Seeking
        },
        name: None,
    }
}

const fn band_src(band: RadioBand) -> u8 {
    match band {
        RadioBand::Fm => AUDIO_SRC_FM,
        RadioBand::Am => AUDIO_SRC_AM,
    }
}

/// A drive with a disc that waits to be played.
const INSERTED: DiscStatus = DiscStatus {
    drive: DiscDrive::Ready,
    fault: DiscFault::None,
    kind: DiscKind::Audio,
    playback: Some(DiscPlayback::Stopped),
    repeat: DiscRepeat::Off,
    shuffle: DiscShuffle::Off,
    folder_changed: false,
};
const NO_DISC: DiscStatus = DiscStatus {
    drive: DiscDrive::Empty,
    kind: DiscKind::Unknown,
    ..INSERTED
};

/// The engine wired to a model of the amplifier that obeys every command it is sent.
struct Car {
    eng: MzdCoreEngine,
    now: u64,
    /// Everything sent to the amplifier or tuner since the last [`Car::take_tx`].
    tx: Vec<(u64, HwBusCommand)>,
    input: u8,
    event_muted: bool,
    soft_muted: bool,
    nav_interrupt: bool,
    /// Station on each band (`RadioBand` as index) and its HD Radio channel, `(0, 1)` while unknown.
    stations: [(u32, u8); 2],
    feedback: SelectFeedback,
    /// What the CD drive answers when it is asked for its status; `None` = there is no drive.
    drive: Option<DiscStatus>,
    drive_requests: Vec<(u64, DiscRequest)>,
    hd_requests: Vec<(u64, HdRadioRequest)>,
    /// Everything else the engine did, and when.
    log: Vec<(u64, String)>,
}

impl Car {
    /// Ignition on, nothing routed yet.
    fn parked(bose_amp: bool) -> Self {
        Self::parked_in(VehicleRegion::Unknown, bose_amp)
    }

    fn parked_in(region: VehicleRegion, bose_amp: bool) -> Self {
        let cfg = EngineConfig {
            region,
            bose_amp,
            ..EngineConfig::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
        eng.set_hal_ready(true);
        Self {
            eng,
            now: 1_000,
            tx: Vec::new(),
            input: AUDIO_SRC_NONE,
            event_muted: false,
            soft_muted: false,
            nav_interrupt: false,
            stations: [(0, 1); 2],
            feedback: SelectFeedback {
                answers: true,
                drop_selects: 0,
                missed_select: false,
            },
            drive: None,
            drive_requests: Vec::new(),
            hd_requests: Vec::new(),
            log: Vec::new(),
        }
    }

    /// Ignition on, a primary Guest connected, and its media routed to the amplifier.
    fn running(bose_amp: bool) -> Self {
        Self::parked(bose_amp).start()
    }

    fn start(self) -> Self {
        let mut car = self;
        car.boot();
        assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
        let ready = HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        };
        assert_eq!(car.cmd(ready), AckStatus::Ok);
        car.take_tx();
        car
    }

    fn boot(&mut self) {
        self.bus(HwBusEvent::VbsReady);
        self.bus(HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        self.settle();
    }

    fn apply(&mut self, mut out: EngineStepOutput) {
        out.hal_events.retain(|e| {
            !matches!(
                e,
                HalEvent::Disc(_)
                    | HalEvent::HdRadio(_)
                    | HalEvent::RadioSearch(_)
                    | HalEvent::Tuner { .. }
            )
        });
        for cmd in std::mem::take(&mut out.bus_tx) {
            match cmd {
                HwBusCommand::Disc(request) => {
                    self.drive_requests.push((self.now, request));
                    if let (DiscRequest::QueryStatus, Some(status)) = (request, self.drive) {
                        self.report_disc(status);
                    }
                    continue;
                }
                HwBusCommand::HdRadio(request) => {
                    self.hd_requests.push((self.now, request));
                    continue;
                }
                _ => out.bus_tx.push(cmd),
            }
            match cmd {
                HwBusCommand::TauMute { muted, mute_type } => match mute_type {
                    MUTE_TYPE_EVENT => self.event_muted = muted,
                    _ => self.soft_muted = muted,
                },
                HwBusCommand::TauSourceSelect { new_src, .. } => {
                    self.feedback.missed_select =
                        self.event_muted && self.feedback.drop_selects > 0;
                    if self.feedback.missed_select {
                        self.feedback.drop_selects -= 1;
                    } else {
                        self.input = new_src;
                        if self.feedback.answers {
                            self.report_source();
                        }
                    }
                }
                HwBusCommand::TauNaviInterrupt(on) => self.nav_interrupt = on,
                HwBusCommand::RadioDirectTune {
                    band,
                    freq_khz,
                    hd_channel,
                } => {
                    // `0x01A1` does not name its band, so it is only right on the selected one.
                    if self.input == band_src(band) {
                        self.stations[band as usize] = (freq_khz, hd_channel);
                    } else {
                        assert!(self.feedback.missed_select, "{cmd:?} on {:#x}", self.input);
                    }
                }
                HwBusCommand::RadioSearch(
                    RadioSearchRequest::StopSeek
                    | RadioSearchRequest::List(false)
                    | RadioSearchRequest::Station { .. },
                ) => {}
                HwBusCommand::RadioSeek { .. } | HwBusCommand::RadioSearch(_) => {
                    if [AUDIO_SRC_FM, AUDIO_SRC_AM].contains(&self.input) {
                        self.stations[usize::from(self.input == AUDIO_SRC_AM)] = (0, 1);
                    } else {
                        assert!(self.feedback.missed_select, "{cmd:?} on {:#x}", self.input);
                    }
                }
                _ => continue,
            }
            self.tx.push((self.now, cmd));
        }
        let did = format!("{out:?}");
        if did != format!("{:?}", EngineStepOutput::default()) {
            self.log.push((self.now, did));
        }
    }

    fn report_disc(&mut self, status: DiscStatus) {
        self.drive = Some(status);
        let report = HwBusEvent::Disc(DiscReport::Status(status));
        let out = self.eng.on_bus_events(&[report], self.now);
        self.apply(out);
    }

    /// What the tuner unit says about itself and the AUX jack.
    fn report_aux(&mut self, tuner_unit: u8, plugged_in: bool) {
        self.bus(HwBusEvent::TauStatus(TauStatusSnapshot {
            connect_standby: Some(tuner_unit),
            aux_connect: Some(plugged_in.into()),
            ..TauStatusSnapshot::default()
        }));
    }

    fn plug_aux(&mut self, plugged_in: bool) {
        self.report_aux(TAU_CONNECT_CONNECTED, plugged_in);
    }

    fn report_source(&mut self) {
        let status = SoundSelectStatusSnapshot {
            active_src: self.input,
            ..SoundSelectStatusSnapshot::default()
        };
        let out = self
            .eng
            .on_bus_events(&[HwBusEvent::SoundSelectStatus(status)], self.now);
        assert!(out.bus_tx.is_empty());
    }

    fn bus(&mut self, ev: HwBusEvent) {
        let out = self.eng.on_bus_events(&[ev], self.now);
        self.apply(out);
    }

    fn cmd_from(&mut self, client: u64, cmd: HalCommand) -> AckStatus {
        let (ack, out) = self
            .eng
            .handle_command_from_peer(cmd, None, client, self.now);
        self.apply(out);
        ack.status
    }

    fn cmd(&mut self, cmd: HalCommand) -> AckStatus {
        self.cmd_from(GUEST, cmd)
    }

    fn choose(&mut self, source: MediaSource) {
        assert_eq!(
            self.cmd(HalCommand::SetMediaSource { source }),
            AckStatus::Ok
        );
    }

    fn tune(&mut self, band: RadioBand, freq_khz: u32) {
        assert_eq!(
            self.cmd(HalCommand::TuneRadio { band, freq_khz }),
            AckStatus::Ok
        );
    }

    fn hd(&mut self, cmd: HdRadioCommand) -> AckStatus {
        self.cmd(HalCommand::HdRadio(cmd))
    }

    fn take_hd(&mut self) -> Vec<HdRadioRequest> {
        self.hd_requests.drain(..).map(|(_, r)| r).collect()
    }

    fn focus(&mut self, stream: AudioStream, active: bool) {
        assert_eq!(
            self.cmd(HalCommand::SetAudioFocus { stream, active }),
            AckStatus::Ok
        );
    }

    fn disconnect(&mut self, client: u64, remaining: usize) {
        let out = self
            .eng
            .on_peer_disconnected(client, false, true, remaining, self.now);
        self.apply(out);
    }

    /// Ignition off until the unit is ready to sleep, then on again with a cold amplifier.
    fn ignition_cycle(&mut self) {
        self.bus(HwBusEvent::AccChanged(false));
        self.run(5_000);
        self.input = AUDIO_SRC_NONE;
        self.event_muted = false;
        self.soft_muted = false;
        self.nav_interrupt = false;
        self.stations = [(0, 1); 2];
        self.take_tx();
        self.bus(HwBusEvent::AccChanged(true));
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms / 10 {
            self.now += 10;
            let out = self.eng.tick(self.now);
            self.apply(out);
        }
    }

    /// Let everything pending play out. Whatever happened before, the amplifier ends up unmuted.
    fn settle(&mut self) {
        self.run(SETTLE_MS);
        assert!(!self.event_muted, "amplifier left muted");
        assert_eq!(
            self.eng
                .audio
                .tau_gate
                .next_deadline_ms(true)
                .filter(|&at| at <= self.now),
            None,
            "nothing due may be left waiting"
        );
    }

    fn take_tx(&mut self) -> Vec<HwBusCommand> {
        self.tx.drain(..).map(|(_, cmd)| cmd).collect()
    }

    fn take_selects(&mut self) -> Vec<HwBusCommand> {
        let mut tx = self.take_tx();
        tx.retain(|c| matches!(c, HwBusCommand::TauSourceSelect { .. }));
        tx
    }

    fn shows_tuner(&self) -> bool {
        self.eng.snapshot(self.now).flags & MzdFlags::MEDIA_SOURCE_TUNER != 0
    }

    fn shows_disc(&self) -> bool {
        self.eng.snapshot(self.now).flags & MzdFlags::MEDIA_SOURCE_DISC != 0
    }

    /// Whether the AUX jack is chosen, and whether something is plugged in.
    fn shows_aux(&self) -> (bool, bool) {
        let state = self.eng.snapshot(self.now);
        (state.is_media_source_aux(), state.is_aux_connected())
    }

    /// A car whose amplifier plays the tuner.
    fn playing_the_radio(bose_amp: bool) -> Self {
        let mut car = Self::running(bose_amp);
        car.choose(MediaSource::Tuner);
        car.settle();
        assert_eq!(car.input, AUDIO_SRC_FM);
        car.take_tx();
        car
    }

    /// A car whose amplifier plays the disc.
    fn playing_a_disc(bose_amp: bool) -> Self {
        let mut car = Self::running(bose_amp);
        car.report_disc(INSERTED);
        car.choose(MediaSource::Disc);
        car.settle();
        assert_eq!(car.input, AUDIO_SRC_CD);
        car.take_tx();
        car
    }
}

// ── 1 & 2. Switching between the Guest's media and the tuner ─────────────────

#[test]
fn choosing_a_source_mutes_selects_tunes_and_unmutes_in_stock_order() {
    for bose in [true, false] {
        let mut car = Car::running(bose);
        assert!(!car.shows_tuner());

        // Tuning beforehand is stored: the tuner is not listening yet.
        car.tune(RadioBand::Fm, 101_500);
        car.settle();
        assert_eq!(car.take_tx(), vec![]);

        let t0 = car.now + 10;
        car.choose(MediaSource::Tuner);
        assert!(car.shows_tuner());
        car.settle();
        assert_eq!(
            std::mem::take(&mut car.tx),
            vec![
                (t0, MUTE),
                (t0 + 60, select(AUDIO_SRC_FM, AUDIO_SRC_CMUMEDIA)),
                (t0 + 260, tune(RadioBand::Fm, 101_500)),
                (t0 + 320, UNMUTE),
            ]
        );

        let t0 = car.now + 10;
        car.choose(MediaSource::Guest);
        assert!(!car.shows_tuner());
        car.settle();
        assert_eq!(
            std::mem::take(&mut car.tx),
            vec![
                (t0, MUTE),
                (t0 + 60, select(AUDIO_SRC_CMUMEDIA, AUDIO_SRC_FM)),
                (t0 + 120, UNMUTE),
            ]
        );
    }
}

#[test]
fn band_change_reselects_the_input_and_same_band_tune_does_not() {
    let mut car = Car::running(true);
    car.choose(MediaSource::Tuner);
    car.settle();
    car.take_tx();

    // Another station on the playing band goes out at once, without a mute.
    car.tune(RadioBand::Fm, 101_500);
    assert_eq!(car.take_tx(), vec![tune(RadioBand::Fm, 101_500)]);
    car.settle();
    assert_eq!(car.take_tx(), vec![]);

    car.tune(RadioBand::Am, 1_010);
    car.settle();
    assert_eq!(
        car.take_tx(),
        vec![
            MUTE,
            select(AUDIO_SRC_AM, AUDIO_SRC_FM),
            tune(RadioBand::Am, 1_010),
            UNMUTE,
        ]
    );
}

#[test]
fn repeating_the_chosen_source_sends_nothing() {
    let mut car = Car::running(true);
    car.choose(MediaSource::Guest);
    car.settle();
    assert_eq!(car.take_tx(), vec![]);

    car.choose(MediaSource::Tuner);
    car.settle();
    car.take_tx();
    car.choose(MediaSource::Tuner);
    car.settle();
    assert_eq!(car.take_tx(), vec![]);
}

#[test]
fn tuning_right_after_choosing_the_tuner_changes_the_station_of_the_running_sequence() {
    let mut car = Car::running(true);
    car.choose(MediaSource::Tuner);
    car.run(20);
    car.tune(RadioBand::Fm, 101_500);
    car.settle();
    assert_eq!(
        car.take_tx(),
        vec![
            MUTE,
            select(AUDIO_SRC_FM, AUDIO_SRC_CMUMEDIA),
            tune(RadioBand::Fm, 101_500),
            UNMUTE,
        ]
    );
}

#[test]
fn a_missed_select_is_retried_and_an_unanswered_one_gives_up_unmuted() {
    let mut car = Car::running(true);
    car.feedback.drop_selects = 2;
    car.choose(MediaSource::Tuner);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_FM);
    // Every attempt switches off the source that was playing before the change.
    assert_eq!(
        car.take_selects(),
        vec![select(AUDIO_SRC_FM, AUDIO_SRC_CMUMEDIA); 3]
    );

    // A volume report proves nothing about the source, so it must not end the retries.
    let mut car = Car::running(true);
    car.feedback.answers = false;
    car.choose(MediaSource::Tuner);
    car.run(400);
    car.bus(HwBusEvent::AmpStatus2(AmpStatus2Snapshot {
        event_mute: Some(false),
        volume: Some(20),
        ..AmpStatus2Snapshot::default()
    }));
    car.settle();
    assert_eq!(car.take_selects().len(), 5);
    car.settle();
    assert_eq!(car.take_tx(), vec![], "retries are bounded");
}

#[test]
fn quick_changes_run_one_after_another_and_the_last_one_wins() {
    let mut car = Car::running(true);
    car.choose(MediaSource::Tuner);
    car.run(100);
    car.choose(MediaSource::Guest);
    car.run(50);
    car.choose(MediaSource::Tuner);
    car.run(10);
    car.choose(MediaSource::Guest);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
    assert_eq!(
        car.take_tx(),
        vec![
            MUTE,
            select(AUDIO_SRC_FM, AUDIO_SRC_CMUMEDIA),
            tune(RadioBand::Fm, 89_900),
            UNMUTE,
            MUTE,
            select(AUDIO_SRC_CMUMEDIA, AUDIO_SRC_FM),
            UNMUTE,
        ]
    );
}

#[test]
fn after_a_seek_only_the_tuner_knows_the_station() {
    let mut car = Car::running(true);
    // Not playing: a seek is one channel step, sent when the tuner is chosen.
    assert_eq!(car.cmd(HalCommand::SeekRadio { up: true }), AckStatus::Ok);
    assert_eq!(car.take_tx(), vec![]);
    car.choose(MediaSource::Tuner);
    car.settle();
    assert!(car.take_tx().contains(&tune(RadioBand::Fm, 90_100)));

    // Playing: the tuner seeks by itself and later selects must not pull it off its station.
    assert_eq!(car.cmd(HalCommand::SeekRadio { up: true }), AckStatus::Ok);
    assert_eq!(car.take_tx(), vec![HwBusCommand::RadioSeek { up: true }]);
    car.choose(MediaSource::Guest);
    car.settle();
    car.take_tx();
    car.choose(MediaSource::Tuner);
    car.settle();
    assert_eq!(
        car.take_tx(),
        vec![MUTE, select(AUDIO_SRC_FM, AUDIO_SRC_CMUMEDIA), UNMUTE]
    );

    // An explicit station is known again.
    car.tune(RadioBand::Am, 1_010);
    car.settle();
    assert!(car.take_tx().contains(&tune(RadioBand::Am, 1_010)));
}

#[test]
fn the_tuner_tells_where_a_seek_stopped() {
    let mut car = Car::running(true);
    let report = |car: &mut Car, band, channel, settled| {
        let event = at_channel(band, channel, settled);
        let out = car.eng.on_bus_events(&[event], car.now);
        let shown = out.hal_events.iter().find_map(|ev| match ev {
            HalEvent::Tuner { freq_khz, .. } => Some(*freq_khz),
            _ => None,
        });
        assert_eq!(out.bus_tx, vec![], "a report changes nothing in the car");
        shown
    };

    // Before a seek the Guest's station counts, whatever the tuner still says.
    assert_eq!(report(&mut car, RadioBand::Fm, 1, true), None);
    car.choose(MediaSource::Tuner);
    car.settle();
    assert!(car.take_tx().contains(&tune(RadioBand::Fm, 89_900)));
    assert_eq!(report(&mut car, RadioBand::Fm, 1, true), None);

    // The old station once more, the way there, and where it stopped.
    assert_eq!(car.cmd(HalCommand::SeekRadio { up: true }), AckStatus::Ok);
    assert_eq!(report(&mut car, RadioBand::Fm, 12, false), None);
    assert_eq!(report(&mut car, RadioBand::Fm, 12, true), Some(89_900));
    assert_eq!(report(&mut car, RadioBand::Fm, 50, false), Some(97_500));
    assert_eq!(report(&mut car, RadioBand::Fm, 68, false), Some(101_100));
    assert_eq!(report(&mut car, RadioBand::Fm, 68, true), None);
    // Nothing that can be right: another band, no channel, above the band.
    assert_eq!(report(&mut car, RadioBand::Am, 60, true), None);
    assert_eq!(report(&mut car, RadioBand::Fm, 0, true), None);
    assert_eq!(report(&mut car, RadioBand::Fm, 103, true), None);

    // That is the station from now on.
    car.choose(MediaSource::Guest);
    car.settle();
    car.take_tx();
    car.choose(MediaSource::Tuner);
    car.settle();
    assert!(car.take_tx().contains(&tune(RadioBand::Fm, 101_100)));

    // The Guest tunes, and a late report does not take that back.
    assert_eq!(car.cmd(HalCommand::SeekRadio { up: true }), AckStatus::Ok);
    car.tune(RadioBand::Fm, 95_500);
    assert_eq!(report(&mut car, RadioBand::Fm, 70, true), None);
}

const fn search(cmd: RadioSearchCommand) -> HalCommand {
    HalCommand::RadioSearch(cmd)
}

const fn asks(request: RadioSearchRequest) -> HwBusCommand {
    HwBusCommand::RadioSearch(request)
}

/// What a Guest is shown of the radio: the station, its name, and what the tuner is doing.
fn shown(car: &mut Car) -> (u32, Option<String>, RadioSearchState) {
    let caps = GUEST_CAP_RADIO_SEARCH;
    let (_, out) =
        car.eng
            .handle_command_from_peer(HalCommand::GuestReady { caps }, None, GUEST, car.now);
    let search = out.unicast_events.into_iter().find_map(|e| match e {
        HalEvent::RadioSearch(state) => Some(state),
        _ => None,
    });
    let tuner = &car.eng.tuner;
    (tuner.freq_khz, tuner.station.clone(), search.unwrap())
}

fn tuner_says(mode: TunerMode, channel: u16, name: &str) -> HwBusEvent {
    HwBusEvent::TunerChannel {
        band: RadioBand::Fm,
        channel,
        mode,
        name: (!name.is_empty()).then(|| name.to_owned()),
    }
}

const SEEK_UP: HwBusCommand = HwBusCommand::RadioSeek { up: true };

#[test]
fn a_scan_goes_from_station_to_station_and_stays_where_it_is_stopped() {
    let mut car = Car::running(true);
    assert_eq!(
        car.cmd(search(RadioSearchCommand::Scan)),
        AckStatus::BlockedByInterlock
    );
    car.choose(MediaSource::Tuner);
    car.settle();
    car.take_tx();

    assert_eq!(car.cmd(search(RadioSearchCommand::Scan)), AckStatus::Ok);
    for (channel, name, freq_khz) in [(20, "KEXA", 91_500), (31, "", 93_700), (36, "KIS", 94_700)] {
        car.run(10);
        assert_eq!(car.take_tx(), [SEEK_UP]);
        car.bus(tuner_says(TunerMode::Seeking, channel - 1, ""));
        car.run(700);
        car.bus(tuner_says(TunerMode::Settled, channel, name));
        car.run(4_980);
        let (shown_khz, shown_name, state) = shown(&mut car);
        assert_eq!(shown_khz, freq_khz);
        assert_eq!(shown_name.unwrap_or_default(), name);
        assert_eq!(state.activity, RadioSearch::Scanning);
        assert_eq!(car.take_tx(), [], "about five seconds of each station");
        car.run(10);
    }
    assert_eq!(car.cmd(search(RadioSearchCommand::Stop)), AckStatus::Ok);
    car.run(10_000);
    assert_eq!(car.take_tx(), []);
    car.bus(tuner_says(TunerMode::Settled, 36, "KISS"));
    let (freq_khz, name, state) = shown(&mut car);
    assert_eq!((freq_khz, name.as_deref()), (94_700, Some("KISS")));
    assert_eq!(state, RadioSearchState::default());

    // It is the chosen station from now on.
    car.choose(MediaSource::Guest);
    car.settle();
    car.choose(MediaSource::Tuner);
    car.settle();
    assert!(car.take_tx().contains(&tune(RadioBand::Fm, 94_700)));
}

#[test]
fn a_scan_that_ends_between_two_stations_brings_the_last_one_back() {
    let on_the_way = || {
        let mut car = Car::playing_the_radio(true);
        car.tune(RadioBand::Fm, 101_500);
        assert_eq!(car.cmd(search(RadioSearchCommand::Scan)), AckStatus::Ok);
        car.run(10);
        car.bus(tuner_says(TunerMode::Seeking, 75, ""));
        car.run(100);
        assert_eq!(car.take_tx().last(), Some(&SEEK_UP));
        car
    };
    let last = tune(RadioBand::Fm, 101_500);

    let mut car = on_the_way();
    assert_eq!(car.cmd(search(RadioSearchCommand::Stop)), AckStatus::Ok);
    car.bus(tuner_says(TunerMode::Seeking, 76, ""));
    car.run(10);
    assert_eq!(car.take_tx(), [asks(RadioSearchRequest::StopSeek), last]);
    car.bus(tuner_says(TunerMode::Settled, 70, "OLD FM"));
    let (freq_khz, name, state) = shown(&mut car);
    assert_eq!((freq_khz, name.as_deref()), (101_500, Some("OLD FM")));
    assert_eq!(state.activity, RadioSearch::Idle);

    // The main loop reads Stop, then drains the tuner's replies before the next tick.
    let mut car = on_the_way();
    assert_eq!(car.cmd(search(RadioSearchCommand::Stop)), AckStatus::Ok);
    car.bus(tuner_says(TunerMode::Settled, 77, "NEW FM"));
    car.run(10);
    assert_eq!(car.take_tx(), [asks(RadioSearchRequest::StopSeek), last]);
    assert_eq!(shown(&mut car).0, 101_500);

    let mut car = on_the_way();
    car.focus(AudioStream::Call, true);
    car.settle();
    assert!(!car.take_tx().contains(&last), "not during the call");
    car.focus(AudioStream::Call, false);
    car.settle();
    assert!(car.take_tx().contains(&last));

    // A list ends there as well, however the tuner got away from the station.
    let mut car = on_the_way();
    assert_eq!(car.cmd(search(RadioSearchCommand::List)), AckStatus::Ok);
    car.run(10);
    assert_eq!(car.cmd(search(RadioSearchCommand::Scan)), AckStatus::Ok);
    car.run(10);
    let all = [
        asks(RadioSearchRequest::StopSeek),
        asks(RadioSearchRequest::List(true)),
        asks(RadioSearchRequest::List(false)),
        last,
        SEEK_UP,
    ];
    assert_eq!(car.take_tx(), all);
    assert_eq!(shown(&mut car).2.activity, RadioSearch::Scanning);
}

#[test]
fn the_station_from_before_plays_again_when_the_list_is_ready() {
    let mut car = Car::playing_the_radio(true);
    car.tune(RadioBand::Fm, 101_500);
    car.bus(tuner_says(TunerMode::Settled, 70, "OLD FM"));
    car.take_tx();
    assert_eq!(car.cmd(search(RadioSearchCommand::List)), AckStatus::Ok);
    car.run(10);
    for channel in 1..=102 {
        car.bus(tuner_says(TunerMode::Listing, channel, ""));
        car.run(100);
    }
    let (freq_khz, name, state) = shown(&mut car);
    assert_eq!((freq_khz, name.as_deref()), (101_500, Some("OLD FM")));
    assert_eq!(state.activity, RadioSearch::Listing);
    car.bus(tuner_says(TunerMode::Settled, 102, ""));
    let found = [(36, "KISS"), (12, "KEXA"), (0, "")];
    for (number, (channel, name)) in (1..).zip(found) {
        car.run(10);
        car.bus(HwBusEvent::ListedStation(ListedStation {
            band: RadioBand::Fm,
            number,
            channel,
            name: (!name.is_empty()).then(|| name.to_owned()),
        }));
    }
    car.run(10);
    let ask = |number| {
        let band = RadioBand::Fm;
        asks(RadioSearchRequest::Station { band, number })
    };
    let all = [
        asks(RadioSearchRequest::List(true)),
        ask(1),
        ask(2),
        ask(3),
        tune(RadioBand::Fm, 101_500),
    ];
    assert_eq!(car.take_tx(), all);
    let (freq_khz, _, state) = shown(&mut car);
    assert_eq!((freq_khz, state.activity), (101_500, RadioSearch::Idle));
    let stations: Vec<_> = state.stations.iter().map(|s| s.freq_khz).collect();
    assert_eq!(stations, [89_900, 94_700]);
}

#[test]
fn whatever_else_the_radio_should_do_ends_a_scan_or_a_list_first() {
    for (cmd, stop) in [
        (RadioSearchCommand::Scan, RadioSearchRequest::StopSeek),
        (RadioSearchCommand::List, RadioSearchRequest::List(false)),
    ] {
        let begin = || {
            let mut car = Car::playing_the_radio(true);
            assert_eq!(car.cmd(search(cmd)), AckStatus::Ok);
            car.run(10);
            car.take_tx();
            car
        };
        let mut car = begin();
        car.tune(RadioBand::Fm, 101_500);
        car.run(100);
        assert_eq!(car.take_tx(), [asks(stop), tune(RadioBand::Fm, 101_500)]);

        let mut car = begin();
        assert_eq!(car.cmd(HalCommand::SeekRadio { up: false }), AckStatus::Ok);
        car.run(100);
        let tx = car.take_tx();
        assert_eq!(tx.first(), Some(&asks(stop)));
        assert_eq!(tx.last(), Some(&HwBusCommand::RadioSeek { up: false }));
        assert_eq!(shown(&mut car).2.activity, RadioSearch::Seeking);

        let mut car = begin();
        car.focus(AudioStream::Call, true);
        car.run(100);
        assert!(car.take_tx().contains(&asks(stop)));
        assert_eq!(shown(&mut car).2.activity, RadioSearch::Idle);

        // Without ignition, nothing is sent any more.
        let mut car = begin();
        car.bus(HwBusEvent::AccChanged(false));
        car.run(5_000);
        assert!(!car.take_tx().contains(&asks(stop)));
        assert_eq!(shown(&mut car).2.activity, RadioSearch::Idle);
    }
}

// ── 3. Everything that restores the base route restores the chosen source ────

#[test]
fn calls_and_voice_win_and_hand_back_to_the_radio() {
    let mut car = Car::running(true);
    car.choose(MediaSource::Tuner);
    car.settle();
    car.take_tx();

    for (stream, src) in [
        (AudioStream::Call, AUDIO_SRC_BTHF),
        (AudioStream::Voice, AUDIO_SRC_RINGTONE_PROMPT),
    ] {
        car.focus(stream, true);
        assert_eq!(car.take_tx(), vec![select(src, AUDIO_SRC_FM)]);
        car.settle();
        assert_eq!(car.input, src);
        car.focus(stream, false);
        assert_eq!(car.take_tx(), vec![select(AUDIO_SRC_FM, src)]);
        car.settle();
        assert_eq!(car.take_tx(), vec![]);
    }
}

#[test]
fn a_change_during_a_call_waits_until_the_call_ends() {
    for bose in [true, false] {
        let mut car = Car::running(bose);
        car.focus(AudioStream::Call, true);
        car.take_tx();
        let call_input = car.input;

        car.choose(MediaSource::Tuner);
        car.tune(RadioBand::Fm, 101_500);
        car.settle();
        assert_eq!(car.take_tx(), vec![], "the call must not be interrupted");
        assert_eq!(car.input, call_input);

        car.focus(AudioStream::Call, false);
        car.settle();
        assert_eq!(car.input, AUDIO_SRC_FM);
        assert!(car.take_tx().contains(&tune(RadioBand::Fm, 101_500)));

        // The way back waits as well, and so does another station.
        car.focus(AudioStream::Voice, true);
        car.take_tx();
        car.tune(RadioBand::Fm, 90_100);
        car.settle();
        assert_eq!(car.take_tx(), vec![]);
        car.focus(AudioStream::Voice, false);
        car.settle();
        assert!(car.take_tx().contains(&tune(RadioBand::Fm, 90_100)));

        car.focus(AudioStream::Call, true);
        car.take_tx();
        car.choose(MediaSource::Guest);
        car.settle();
        assert_eq!(car.take_tx(), vec![]);
        car.focus(AudioStream::Call, false);
        car.settle();
        assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
    }
}

#[test]
fn retries_of_a_change_do_not_cut_into_a_call() {
    let mut car = Car::running(true);
    car.feedback.answers = false;
    car.choose(MediaSource::Tuner);
    car.run(400);
    car.take_tx();
    car.focus(AudioStream::Call, true);
    assert_eq!(car.take_tx(), vec![select(AUDIO_SRC_BTHF, AUDIO_SRC_FM)]);
    car.settle();
    assert_eq!(car.take_tx(), vec![]);

    // A call that starts in the middle of the sequence gets the input as soon as it is over.
    let mut car = Car::running(true);
    car.choose(MediaSource::Tuner);
    car.run(20);
    car.focus(AudioStream::Call, true);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_BTHF);
    car.focus(AudioStream::Call, false);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_FM);
}

#[test]
fn a_change_cut_off_by_a_voice_session_is_repeated_with_its_station() {
    let mut car = Car::running(true);
    car.tune(RadioBand::Fm, 101_500);
    car.feedback.drop_selects = 1;
    car.choose(MediaSource::Tuner);
    car.run(400);
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);

    // The session starts before the first retry. Handing back selects FM but does not tune it.
    car.focus(AudioStream::Voice, true);
    car.run(1_000);
    car.focus(AudioStream::Voice, false);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_FM);
    assert_eq!(car.stations[RadioBand::Fm as usize], (101_500, 1));
}

#[test]
fn the_first_route_and_every_ignition_wake_go_straight_to_the_radio() {
    for bose in [true, false] {
        // Chosen before the amplifier was routed for the first time.
        let mut car = Car::parked(bose);
        car.choose(MediaSource::Tuner);
        assert_eq!(car.take_tx(), vec![]);
        car.boot();
        assert_eq!(
            car.take_selects(),
            vec![select(AUDIO_SRC_FM, AUDIO_SRC_NONE)]
        );

        car.tune(RadioBand::Am, 1_010);
        car.settle();
        car.ignition_cycle();
        assert!(car.shows_tuner());
        assert_eq!(car.take_tx(), vec![], "the amplifier is still waking up");
        // The first two selects get lost, so the wake route needs its retries.
        car.feedback.drop_selects = 2;
        car.settle();
        assert_eq!(car.input, AUDIO_SRC_AM);
        let tx = car.take_tx();
        assert!(tx.contains(&tune(RadioBand::Am, 1_010)));
        assert!(!tx.contains(&select(AUDIO_SRC_CMUMEDIA, AUDIO_SRC_NONE)));
    }
}

#[test]
fn a_late_bose_wake_selects_the_radio_again() {
    let mut car = Car::parked(false);
    car.choose(MediaSource::Tuner);
    car.boot();
    car.take_tx();
    car.bus(HwBusEvent::AmpTrim { bose_amp: true });
    car.settle();
    assert_eq!(
        car.take_tx(),
        vec![
            MUTE,
            select(AUDIO_SRC_FM, AUDIO_SRC_NONE),
            tune(RadioBand::Fm, 89_900),
            UNMUTE,
        ]
    );
}

// ── 4. Navigation prompts over the radio ─────────────────────────────────────

#[test]
fn navigation_interrupts_the_radio_without_changing_the_source() {
    for bose in [true, false] {
        let mut car = Car::running(bose);
        car.choose(MediaSource::Tuner);
        car.settle();
        car.take_tx();
        car.focus(AudioStream::Nav, true);
        assert_eq!(car.take_tx(), vec![HwBusCommand::TauNaviInterrupt(true)]);
        car.focus(AudioStream::Nav, false);
        assert_eq!(car.take_tx(), vec![HwBusCommand::TauNaviInterrupt(false)]);
        assert_eq!(car.input, AUDIO_SRC_FM);

        // Tuning goes on underneath a prompt.
        car.focus(AudioStream::Nav, true);
        car.take_tx();
        car.tune(RadioBand::Fm, 101_500);
        assert_eq!(car.take_tx(), vec![tune(RadioBand::Fm, 101_500)]);
    }
}

#[test]
fn a_change_during_a_prompt_keeps_the_prompt_audible() {
    for bose in [true, false] {
        let mut car = Car::running(bose);
        car.focus(AudioStream::Nav, true);
        car.take_tx();
        car.choose(MediaSource::Tuner);
        car.settle();
        assert_eq!(
            car.take_tx(),
            vec![
                MUTE,
                select(AUDIO_SRC_FM, AUDIO_SRC_CMUMEDIA),
                tune(RadioBand::Fm, 89_900),
                UNMUTE,
                HwBusCommand::TauNaviInterrupt(true),
            ]
        );

        // Standard cars play prompts on the Guest's own media input, without an interrupt.
        car.choose(MediaSource::Guest);
        car.settle();
        assert_eq!(car.nav_interrupt, bose);
        car.focus(AudioStream::Nav, false);
        assert!(!car.nav_interrupt);
    }
}

// ── Standard trims: calls stay on the Guest's media input ────────────────────

#[test]
fn standard_cars_leave_the_radio_for_calls_and_send_nothing_without_it() {
    let mut car = Car::running(false);
    for stream in [AudioStream::Nav, AudioStream::Voice, AudioStream::Call] {
        car.focus(stream, true);
        car.focus(stream, false);
    }
    car.settle();
    assert_eq!(car.take_tx(), vec![], "nothing to switch without the radio");

    car.choose(MediaSource::Tuner);
    car.settle();
    car.take_tx();
    car.focus(AudioStream::Voice, true);
    car.focus(AudioStream::Call, true);
    car.settle();
    assert_eq!(
        car.take_tx(),
        vec![select(AUDIO_SRC_CMUMEDIA, AUDIO_SRC_FM)]
    );
    car.focus(AudioStream::Voice, false);
    car.focus(AudioStream::Call, false);
    car.settle();
    assert_eq!(
        car.take_tx(),
        vec![select(AUDIO_SRC_FM, AUDIO_SRC_CMUMEDIA)]
    );
}

// ── 5. Fallback when the Guest goes away ─────────────────────────────────────

#[test]
fn losing_the_guest_falls_back_to_guest_media() {
    // The primary Guest goes away, no matter who chose the tuner or who stays connected.
    let mut car = Car::running(true);
    car.choose(MediaSource::Tuner);
    car.settle();
    car.disconnect(GUEST, 1);
    assert!(!car.shows_tuner());
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);

    // A one-shot tool next to a running Guest neither owns nor resets the choice.
    let mut car = Car::running(true);
    let tuner = HalCommand::SetMediaSource {
        source: MediaSource::Tuner,
    };
    assert_eq!(car.cmd_from(TOOL, tuner.clone()), AckStatus::Ok);
    car.disconnect(TOOL, 1);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_FM);
    car.disconnect(GUEST, 0);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);

    // Without a primary Guest, whoever chose the tuner owns the choice.
    let mut car = Car::parked(true);
    car.boot();
    assert_eq!(car.cmd_from(TOOL, tuner.clone()), AckStatus::Ok);
    car.disconnect(TOOL, 1);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);

    // A crash in the middle of the sequence still ends unmuted on the Guest's media.
    let mut car = Car::running(true);
    car.choose(MediaSource::Tuner);
    car.run(30);
    assert!(car.event_muted);
    let out = car.eng.on_guest_count_changed(0, car.now);
    car.apply(out);
    assert!(!car.shows_tuner());
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
}

// ── 6. Rejected while the amplifier is off ───────────────────────────────────

#[test]
fn rejected_while_the_ignition_is_off() {
    let mut car = Car::running(true);
    car.choose(MediaSource::Tuner);
    car.settle();
    car.bus(HwBusEvent::AccChanged(false));
    car.run(5_000);
    car.take_tx();

    for source in [MediaSource::Guest, MediaSource::Tuner] {
        let status = car.cmd(HalCommand::SetMediaSource { source });
        assert_eq!(status, AckStatus::BlockedByInterlock);
        assert!(car.shows_tuner(), "a rejected command changes nothing");
    }
    // Tuning is still stored, as before, but nothing goes out before the ignition is back on.
    car.tune(RadioBand::Fm, 101_500);
    car.run(1_000);
    assert_eq!(car.take_tx(), vec![]);
    car.bus(HwBusEvent::AccChanged(true));
    car.settle();
    assert!(car.take_tx().contains(&tune(RadioBand::Fm, 101_500)));
}

// ── 7. Mute and volume are untouched ─────────────────────────────────────────

#[test]
fn a_change_leaves_the_users_mute_and_volume_alone() {
    let mut car = Car::running(true);
    assert_eq!(car.cmd(HalCommand::SetMute { muted: true }), AckStatus::Ok);
    assert!(car.soft_muted);
    car.choose(MediaSource::Tuner);
    car.settle();
    assert!(car.soft_muted, "changing the source must not unmute");
    car.take_tx();

    // Mute works on the radio exactly as it does on the Guest's media.
    assert_eq!(car.cmd(HalCommand::SetMute { muted: false }), AckStatus::Ok);
    assert_eq!(
        car.take_tx(),
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_SOFT,
        }]
    );
}

// ── The CD drive, by the same rules ──────────────────────────────────────────

#[test]
fn a_disc_is_chosen_like_the_tuner_once_it_can_be_played() {
    for bose in [true, false] {
        let mut car = Car::running(bose);
        let disc = HalCommand::SetMediaSource {
            source: MediaSource::Disc,
        };
        assert_eq!(car.cmd(disc.clone()), AckStatus::BlockedByInterlock);
        car.report_disc(NO_DISC);
        assert_eq!(car.cmd(disc), AckStatus::BlockedByInterlock);
        car.settle();
        assert_eq!(car.take_tx(), vec![]);

        car.report_disc(INSERTED);
        car.choose(MediaSource::Disc);
        assert!(car.shows_disc() && !car.shows_tuner());
        car.settle();
        let to_disc = |from| vec![MUTE, select(AUDIO_SRC_CD, from), UNMUTE];
        assert_eq!(car.take_tx(), to_disc(AUDIO_SRC_CMUMEDIA));
        // Playing is up to the Guest.
        let played = |(_, r): &(u64, DiscRequest)| *r != DiscRequest::QueryStatus;
        assert!(!car.drive_requests.iter().any(played));

        car.choose(MediaSource::Tuner);
        assert!(car.shows_tuner() && !car.shows_disc());
        car.settle();
        assert!(car.take_tx().contains(&select(AUDIO_SRC_FM, AUDIO_SRC_CD)));
        car.choose(MediaSource::Disc);
        car.settle();
        assert_eq!(car.take_tx(), to_disc(AUDIO_SRC_FM));
    }
}

#[test]
fn calls_and_voice_win_and_hand_back_to_the_disc() {
    for (bose, stream, src) in [
        (true, AudioStream::Call, AUDIO_SRC_BTHF),
        (true, AudioStream::Voice, AUDIO_SRC_RINGTONE_PROMPT),
        (false, AudioStream::Call, AUDIO_SRC_CMUMEDIA),
        (false, AudioStream::Voice, AUDIO_SRC_CMUMEDIA),
    ] {
        let mut car = Car::playing_a_disc(bose);
        car.focus(stream, true);
        car.settle();
        assert_eq!(car.input, src);
        car.focus(stream, false);
        car.settle();
        assert_eq!(
            car.take_tx(),
            vec![select(src, AUDIO_SRC_CD), select(AUDIO_SRC_CD, src)]
        );
        car.focus(AudioStream::Nav, true);
        assert!(car.nav_interrupt);
        assert_eq!(car.input, AUDIO_SRC_CD);
    }
}

#[test]
fn a_disc_that_is_gone_hands_back_to_the_guest() {
    let gone = [
        NO_DISC,
        DiscStatus {
            drive: DiscDrive::Ejecting,
            ..NO_DISC
        },
        DiscStatus {
            drive: DiscDrive::Fault,
            fault: DiscFault::TooHot,
            ..NO_DISC
        },
    ];
    for status in gone {
        let mut car = Car::playing_a_disc(true);
        car.report_disc(status);
        car.settle();
        assert!(!car.shows_disc());
        assert_eq!(
            car.take_tx(),
            vec![MUTE, select(AUDIO_SRC_CMUMEDIA, AUDIO_SRC_CD), UNMUTE]
        );
        // Another disc does not take the amplifier by itself.
        car.report_disc(INSERTED);
        car.settle();
        assert_eq!(car.take_tx(), vec![]);

        // A call goes on undisturbed, and ends on the Guest's media.
        let mut car = Car::playing_a_disc(true);
        car.focus(AudioStream::Call, true);
        car.settle();
        car.take_tx();
        car.report_disc(status);
        car.settle();
        assert_eq!(car.take_tx(), vec![]);
        car.focus(AudioStream::Call, false);
        car.settle();
        assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
        assert!(!car.take_selects().iter().any(
            |c| matches!(c, HwBusCommand::TauSourceSelect { new_src, .. } if *new_src == AUDIO_SRC_CD)
        ));

        // The tuner has nothing to do with the disc.
        let mut car = Car::playing_a_disc(true);
        car.choose(MediaSource::Tuner);
        car.report_disc(status);
        car.settle();
        assert_eq!(car.input, AUDIO_SRC_FM);
    }
}

#[test]
fn the_choice_of_the_disc_survives_the_ignition_if_the_drive_does() {
    let mut car = Car::playing_a_disc(true);
    // It first says that it is idle, and what is in it a little later.
    car.drive = Some(DiscStatus {
        kind: DiscKind::Unknown,
        ..INSERTED
    });
    car.ignition_cycle();
    assert!(car.shows_disc());
    car.run(3_000);
    assert!(car.shows_disc());
    car.drive = Some(INSERTED);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_CD);
    assert_eq!(
        car.take_selects(),
        vec![select(AUDIO_SRC_CD, AUDIO_SRC_NONE)]
    );

    // This time it does not come back.
    car.drive = None;
    car.ignition_cycle();
    car.drive_requests.clear();
    car.run(9_000);
    assert_eq!(car.input, AUDIO_SRC_CD);
    car.run(10_000);
    car.settle();
    assert!(!car.shows_disc());
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
    assert_eq!(car.drive_requests.len(), 10);
}

#[test]
fn losing_the_guest_gives_up_its_disc() {
    let mut car = Car::playing_a_disc(true);
    car.disconnect(GUEST, 1);
    assert!(!car.shows_disc());
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
}

#[test]
fn the_drive_gets_nothing_while_the_ignition_is_off() {
    let mut car = Car::playing_a_disc(true);
    car.bus(HwBusEvent::AccChanged(false));
    car.drive_requests.clear();
    for cmd in [DiscCommand::Play, DiscCommand::Eject, DiscCommand::ListRoot] {
        let status = car.cmd(HalCommand::Disc(cmd));
        assert_eq!(status, AckStatus::BlockedByInterlock);
    }
    let disc = HalCommand::SetMediaSource {
        source: MediaSource::Disc,
    };
    assert_eq!(car.cmd(disc), AckStatus::BlockedByInterlock);
    car.run(20_000);
    assert_eq!(car.drive_requests, []);
}

#[test]
fn the_aux_jack_is_chosen_like_the_tuner() {
    for (bose, call) in [(true, AUDIO_SRC_BTHF), (false, AUDIO_SRC_CMUMEDIA)] {
        let mut car = Car::running(bose);
        assert!(car.eng.build_hello().has_aux);
        // Nobody has said that something is plugged in, but the driver may know better.
        car.choose(MediaSource::Aux);
        assert_eq!(car.shows_aux(), (true, false));
        car.settle();
        let to_aux = |from| vec![MUTE, select(AUDIO_SRC_AUX, from), UNMUTE];
        assert_eq!(car.take_tx(), to_aux(AUDIO_SRC_CMUMEDIA));

        car.choose(MediaSource::Tuner);
        assert_eq!(car.shows_aux(), (false, false));
        car.settle();
        assert!(car.take_tx().contains(&select(AUDIO_SRC_FM, AUDIO_SRC_AUX)));
        car.choose(MediaSource::Aux);
        car.settle();
        assert_eq!(car.take_tx(), to_aux(AUDIO_SRC_FM));

        for (active, input) in [(true, call), (false, AUDIO_SRC_AUX)] {
            car.focus(AudioStream::Call, active);
            car.settle();
            assert_eq!(car.input, input);
        }
        car.disconnect(GUEST, 1);
        car.settle();
        assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
        assert_eq!(car.shows_aux(), (false, false));

        car.bus(HwBusEvent::AccChanged(false));
        let source = MediaSource::Aux;
        let aux = HalCommand::SetMediaSource { source };
        assert_eq!(car.cmd(aux), AckStatus::BlockedByInterlock);
    }
}

#[test]
fn pulling_the_aux_plug_hands_back_to_the_guest_after_a_moment() {
    let mut car = Car::running(true);
    // Plugging something in does not take the amplifier by itself.
    car.plug_aux(true);
    car.settle();
    assert_eq!(car.shows_aux(), (false, true));
    assert_eq!(car.take_tx(), vec![]);
    car.choose(MediaSource::Aux);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_AUX);

    // A loose plug.
    car.plug_aux(false);
    assert_eq!(car.shows_aux(), (true, false));
    car.run(AUX_GONE_MS - 100);
    car.plug_aux(true);
    car.settle();
    assert_eq!(car.shows_aux(), (true, true));
    assert_eq!(car.input, AUDIO_SRC_AUX);

    car.plug_aux(false);
    car.run(AUX_GONE_MS - 100);
    assert_eq!(car.input, AUDIO_SRC_AUX);
    car.settle();
    assert_eq!(car.shows_aux(), (false, false));
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
    // Who chooses it now has a reason.
    car.choose(MediaSource::Aux);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_AUX);

    // The tuner has nothing to do with the plug.
    car.plug_aux(true);
    car.choose(MediaSource::Tuner);
    car.plug_aux(false);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_FM);
}

#[test]
fn the_choice_of_aux_survives_the_ignition_if_the_plug_is_still_in() {
    let mut car = Car::running(true);
    car.plug_aux(true);
    car.choose(MediaSource::Aux);
    car.settle();
    car.take_tx();
    // The tuner unit falls asleep, and does not notice the plug at once when it wakes up.
    car.report_aux(TAU_CONNECT_STANDBY, false);
    car.ignition_cycle();
    assert_eq!(car.shows_aux(), (true, true));
    car.plug_aux(false);
    car.run(2_000);
    car.plug_aux(true);
    car.settle();
    assert_eq!(car.shows_aux(), (true, true));
    assert_eq!(car.input, AUDIO_SRC_AUX);

    car.ignition_cycle();
    car.plug_aux(false);
    car.settle();
    car.settle();
    assert_eq!(car.shows_aux(), (false, false));
    assert_eq!(car.input, AUDIO_SRC_CMUMEDIA);
}

/// Thirty seconds with Reverse twice, a new volume, mute and the ignition off after ten. In every
/// moment, `chatter` can happen as well. Returns the car and when the trip began.
fn trip(mut car: Car, mut chatter: impl FnMut(&mut Car, u64)) -> (Car, u64) {
    // A Guest that leaves the camera to `mzdd`, and a camera that is off since it was not needed.
    let out = car.eng.on_guest_count_changed(1, car.now);
    car.apply(out);
    assert_eq!(car.cmd(HalCommand::GuestReady { caps: 0 }), AckStatus::Ok);
    car.run(40_000);
    let start = car.now;
    car.log.clear();
    car.drive_requests.clear();
    car.hd_requests.clear();
    for step in 0..3_000u64 {
        car.now += 10;
        // The bus of a real car is never silent either.
        car.bus(HwBusEvent::HeartbeatRequest);
        chatter(&mut car, step);
        match step {
            100 | 900 => {
                let out = car.eng.on_gpio43_edge(true, car.now);
                car.apply(out);
            }
            110 | 910 => car.bus(HwBusEvent::ReverseRaw(true)),
            200 => assert_eq!(
                car.cmd(HalCommand::SetVolume {
                    stream: None,
                    level: 21
                }),
                AckStatus::Ok
            ),
            // The first time the Guest gives up the screen, the second time it does not.
            105 => assert_eq!(car.cmd(HalCommand::DrmYielded), AckStatus::Ok),
            500 => {
                let out = car.eng.on_gpio43_edge(false, car.now);
                car.apply(out);
                car.bus(HwBusEvent::ReverseRaw(false));
                assert_eq!(car.cmd(HalCommand::ClaimDrmMaster), AckStatus::Ok);
            }
            600 => assert_eq!(car.cmd(HalCommand::SetMute { muted: true }), AckStatus::Ok),
            // The ignition goes off in Reverse, and forward again after that.
            1_000 => car.bus(HwBusEvent::AccChanged(false)),
            1_010 => car.bus(HwBusEvent::SafeShutdown),
            1_100 => {
                let out = car.eng.on_gpio43_edge(false, car.now);
                car.apply(out);
                car.bus(HwBusEvent::ReverseRaw(false));
            }
            _ => {}
        }
        let out = car.eng.tick(car.now);
        car.apply(out);
    }
    (car, start)
}

/// Everything but the chatter has to happen in the same way and in the same moment.
fn assert_not_disturbed(with: &Car, without: &Car) {
    for (did, times) in [
        ("CameraPower(true)", 1),
        ("CameraPower(false)", 1),
        ("YieldDrmMaster", 2),
        ("drm_failover_mode: Some(ReverseCamera)", 2),
        ("TauVolume(21)", 1),
        ("PowerdownReady", 1),
    ] {
        let seen = without.log.iter().filter(|(_, o)| o.contains(did)).count();
        assert_eq!(seen, times, "{did}");
    }
    assert_eq!(with.log, without.log);
}

/// The same trip twice: in a car whose disc plays while its Guest floods the drive with commands, and
/// in a car without a drive.
#[test]
fn reverse_volume_and_power_off_do_not_notice_the_drive() {
    let (with, start) = trip(Car::playing_a_disc(true), |car, step| {
        if step == 0 {
            car.report_disc(DiscStatus {
                playback: Some(DiscPlayback::Playing),
                ..INSERTED
            });
        }
        let time = DiscReport::Time {
            track: 1,
            elapsed_s: (step / 100) as u32,
        };
        car.bus(HwBusEvent::Disc(time));
        for cmd in [DiscCommand::Next, DiscCommand::Pause, DiscCommand::Play] {
            let _ = car.cmd(HalCommand::Disc(cmd));
        }
    });
    // One request in 50 ms, and none after the ignition went off.
    assert!(with.drive_requests.len() > 100);
    let gaps = with.drive_requests.windows(2).map(|w| w[1].0 - w[0].0);
    assert!(gaps.min() >= Some(50));
    assert!(with.drive_requests.last().unwrap().0 <= start + 10_010);

    let mut car = Car::running(true);
    car.settle();
    let (without, _) = trip(car, |_, _| {});
    assert_not_disturbed(&with, &without);
}

// ── HD Radio, which the tuner does by itself ─────────────────────────────────

#[test]
fn the_tuner_is_told_to_use_hd_radio_whenever_it_starts_to_play() {
    let on = vec![HdRadioRequest::SetOn(true)];
    for bose in [true, false] {
        let mut car = Car::running(bose);
        car.run(10_000);
        assert_eq!(car.take_hd(), vec![]);
        car.choose(MediaSource::Tuner);
        car.settle();
        let tuned = |(_, cmd): &&(u64, HwBusCommand)| *cmd == tune(RadioBand::Fm, 89_900);
        let tuned_at = car.tx.iter().find(tuned).unwrap().0;
        assert!(car.hd_requests[0].0 >= tuned_at);
        assert_eq!(car.take_hd(), on);

        // It plays on below a call.
        for stream in [AudioStream::Call, AudioStream::Voice, AudioStream::Nav] {
            car.focus(stream, true);
            car.settle();
            car.focus(stream, false);
            car.settle();
        }
        assert_eq!(car.take_hd(), vec![]);
        car.tune(RadioBand::Am, 1_010);
        car.settle();
        assert_eq!(car.take_hd(), on);
        car.ignition_cycle();
        car.settle();
        assert_eq!(car.take_hd(), on);
    }
}

#[test]
fn cars_for_other_regions_have_no_hd_radio() {
    let mut car = Car::parked_in(VehicleRegion::Europe, true).start();
    car.choose(MediaSource::Tuner);
    car.settle();
    assert_eq!(car.input, AUDIO_SRC_FM);
    assert_eq!(car.take_hd(), vec![]);
    let status = car.hd(HdRadioCommand::SetOn(false));
    assert_eq!(status, AckStatus::Unsupported);
}

#[test]
fn an_hd_channel_comes_back_with_the_radio() {
    let hd = |channel| HdRadioCommand::Tune {
        freq_khz: 98_700,
        channel,
    };
    let mut car = Car::running(true);
    assert_eq!(car.hd(hd(2)), AckStatus::Ok);
    assert_eq!(car.take_tx(), vec![]);
    car.choose(MediaSource::Tuner);
    car.settle();
    assert!(car.take_tx().contains(&tune_hd(98_700, 2)));
    // The sound of the same station goes on, so nothing is muted.
    assert_eq!(car.hd(hd(3)), AckStatus::Ok);
    assert_eq!(car.take_tx(), vec![tune_hd(98_700, 3)]);

    car.choose(MediaSource::Guest);
    car.settle();
    car.take_tx();
    car.choose(MediaSource::Tuner);
    car.settle();
    assert!(car.take_tx().contains(&tune_hd(98_700, 3)));
    car.ignition_cycle();
    car.settle();
    assert!(car.take_tx().contains(&tune_hd(98_700, 3)));

    // A station that is tuned or found starts with HD1.
    car.tune(RadioBand::Fm, 98_700);
    assert_eq!(car.take_tx(), vec![tune(RadioBand::Fm, 98_700)]);
    assert_eq!(car.hd(hd(2)), AckStatus::Ok);
    car.choose(MediaSource::Guest);
    car.settle();
    assert_eq!(car.cmd(HalCommand::SeekRadio { up: true }), AckStatus::Ok);
    car.take_tx();
    car.choose(MediaSource::Tuner);
    car.settle();
    assert!(car.take_tx().contains(&tune(RadioBand::Fm, 98_900)));
}

#[test]
fn switching_hd_radio_off_leaves_the_channels_that_need_it() {
    let hd2 = HdRadioCommand::Tune {
        freq_khz: 98_700,
        channel: 2,
    };
    let mut car = Car::playing_the_radio(true);
    assert_eq!(car.hd(hd2), AckStatus::Ok);
    car.settle();
    car.take_tx();
    car.take_hd();
    assert_eq!(car.hd(HdRadioCommand::SetOn(false)), AckStatus::Ok);
    assert_eq!(car.take_tx(), vec![tune(RadioBand::Fm, 98_700)]);
    car.settle();
    assert_eq!(car.take_hd(), vec![HdRadioRequest::SetOn(false)]);
    assert!(!car.eng.export_hw_prefs().hd_radio);
    assert_eq!(car.hd(hd2), AckStatus::BlockedByInterlock);

    // Back on HD1 there is nothing to leave.
    assert_eq!(car.hd(HdRadioCommand::SetOn(true)), AckStatus::Ok);
    assert_eq!(car.hd(HdRadioCommand::SetOn(false)), AckStatus::Ok);
    assert_eq!(car.hd(HdRadioCommand::SetOn(true)), AckStatus::Ok);
    car.settle();
    assert_eq!(car.take_tx(), vec![]);
    assert_eq!(car.take_hd(), vec![HdRadioRequest::SetOn(true)]);
    assert!(car.eng.export_hw_prefs().hd_radio);
}

#[test]
fn guests_see_hd_radio_if_they_ask_for_it() {
    let mut car = Car::playing_the_radio(true);
    let mut ready = |caps| {
        let (_, out) =
            car.eng
                .handle_command_from_peer(HalCommand::GuestReady { caps }, None, GUEST, car.now);
        out.unicast_events
    };
    let is_hd = |e: &HalEvent| matches!(e, HalEvent::HdRadio(_));
    assert!(!ready(0).iter().any(is_hd));
    let quiet = HdRadioState {
        on: true,
        channel: 1,
        ..HdRadioState::default()
    };
    assert!(ready(GUEST_CAP_HD_RADIO).contains(&HalEvent::HdRadio(quiet.clone())));

    let report = HdRadioReport::Status {
        on: Some(true),
        reception: Some(HdReception {
            in_hd: true,
            digital: true,
            lost: false,
            channel: 1,
            channels: 0b11,
        }),
    };
    car.bus(HwBusEvent::HdRadio(report));
    car.now += 10;
    let events = car.eng.tick(car.now).hal_events;
    let digital = HdRadioState {
        status: HdRadioStatus::Digital,
        channels: 0b11,
        ..quiet
    };
    assert!(events.contains(&HalEvent::HdRadio(digital)));
    // Everybody else sees it in the tuner's state.
    let is_hd1 = |e: &HalEvent| {
        matches!(
            e,
            HalEvent::Tuner {
                hd_subchannel: Some(1),
                ..
            }
        )
    };
    assert!(events.iter().any(is_hd1), "{events:?}");
}

#[test]
fn a_long_seek_does_not_take_hd_radio_along() {
    let mut car = Car::playing_the_radio(true);
    let digital = HwBusEvent::HdRadio(HdRadioReport::Status {
        on: None,
        reception: Some(HdReception {
            in_hd: true,
            digital: true,
            lost: false,
            channel: 1,
            channels: 0b1,
        }),
    });
    let shown = |car: &mut Car| {
        let caps = GUEST_CAP_HD_RADIO;
        let ready = HalCommand::GuestReady { caps };
        let (_, out) = car
            .eng
            .handle_command_from_peer(ready, None, GUEST, car.now);
        out.unicast_events.iter().find_map(|e| match e {
            HalEvent::HdRadio(state) => Some(state.status),
            _ => None,
        })
    };
    car.bus(digital.clone());
    car.run(100);
    assert_eq!(shown(&mut car), Some(HdRadioStatus::Digital));

    let channel = |channel, settled| at_channel(RadioBand::Fm, channel, settled);
    assert_eq!(car.cmd(HalCommand::SeekRadio { up: true }), AckStatus::Ok);
    for passing in 13..23 {
        car.bus(channel(passing, false));
        car.run(500);
        assert_eq!(shown(&mut car), Some(HdRadioStatus::Analog), "{passing}");
    }
    car.bus(channel(23, true));
    car.bus(digital);
    car.run(100);
    assert_eq!(shown(&mut car), Some(HdRadioStatus::Digital));
}

/// The same trip twice, while the tuner talks about HD Radio without a pause and while it does not.
#[test]
fn reverse_volume_and_power_off_do_not_notice_hd_radio() {
    let (with, start) = trip(Car::playing_the_radio(true), |car, step| {
        let digital = step / 50 % 2 == 0;
        for report in [
            HdRadioReport::Status {
                on: Some(step % 200 != 0),
                reception: Some(HdReception {
                    in_hd: true,
                    digital,
                    lost: !digital,
                    channel: 1 + (step / 300 % 2) as u8,
                    channels: step as u8,
                }),
            },
            HdRadioReport::News([true; 4]),
            HdRadioReport::Text(HdText::Title, Some(format!("Song {step}"))),
        ] {
            car.bus(HwBusEvent::HdRadio(report));
        }
    });
    assert!(with.hd_requests.len() > 2, "{:?}", with.hd_requests);
    assert!(with.hd_requests.last().unwrap().0 <= start + 10_010);
    let (without, _) = trip(Car::playing_the_radio(true), |_, _| {});
    assert_not_disturbed(&with, &without);
}

#[test]
fn reverse_volume_and_power_off_do_not_notice_a_loose_aux_plug() {
    let playing_aux = || {
        let mut car = Car::running(true);
        car.plug_aux(true);
        car.choose(MediaSource::Aux);
        car.settle();
        car
    };
    let (with, _) = trip(playing_aux(), |car, step| car.plug_aux(step % 2 == 0));
    let (without, _) = trip(playing_aux(), |_, _| {});
    assert_not_disturbed(&with, &without);
}

// ── Any order of events ──────────────────────────────────────────────────────

/// Drive long pseudo-random mixes of everything above and check after each burst that the
/// amplifier plays what it should, unmuted.
#[test]
fn any_order_of_events_settles_on_the_right_source() {
    for seed in 0..24u32 {
        let bose = seed % 2 == 0;
        let mut car = Car::running(bose);
        let mut next = sequence(seed);
        car.report_disc(INSERTED);
        let (mut source, mut band) = (MediaSource::Guest, RadioBand::Fm);
        // The station the Guest was told about, with its HD Radio channel; `None` after a seek.
        let mut station = Some((89_900, 1));
        let (mut nav, mut voice, mut call) = (false, false, false);
        // Whether something is in the AUX jack, and since when nothing is any more.
        let (mut plugged_in, mut pulled_ms) = (false, None);
        let pulled = |now: u64, pulled_ms: &mut Option<u64>, source: &mut MediaSource| {
            if pulled_ms.is_some_and(|t| now >= t + AUX_GONE_MS) {
                *pulled_ms = None;
                if *source == MediaSource::Aux {
                    *source = MediaSource::Guest;
                }
            }
        };
        for burst in 0..40 {
            for _ in 0..=next(5) {
                pulled(car.now, &mut pulled_ms, &mut source);
                match next(17) {
                    15 => {
                        // Rejected while nobody hears the radio. Then the tuner decides.
                        let scan = search(RadioSearchCommand::Scan);
                        if car.cmd(scan) == AckStatus::Ok {
                            station = None;
                        }
                    }
                    16 => {
                        let _ = car.cmd(search(RadioSearchCommand::List));
                    }
                    13 => {
                        source = MediaSource::Aux;
                        car.choose(source);
                    }
                    14 => {
                        let is_in = next(2) == 0;
                        car.plug_aux(is_in);
                        if is_in != plugged_in {
                            pulled_ms = (!is_in).then_some(car.now);
                        }
                        plugged_in = is_in;
                    }
                    0 | 1 => {
                        source = [MediaSource::Guest, MediaSource::Tuner][next(2) as usize];
                        car.choose(source);
                    }
                    10 => {
                        // Rejected without a disc, and until the drive has answered after a wake.
                        let disc = HalCommand::SetMediaSource {
                            source: MediaSource::Disc,
                        };
                        if car.cmd(disc) == AckStatus::Ok {
                            source = MediaSource::Disc;
                        }
                    }
                    11 => {
                        let is_in = next(3) != 0;
                        car.report_disc(if is_in { INSERTED } else { NO_DISC });
                        if !is_in && source == MediaSource::Disc {
                            source = MediaSource::Guest;
                        }
                    }
                    2 => {
                        band = [RadioBand::Fm, RadioBand::Am][next(2) as usize];
                        let freq_khz = [101_500, 1_010][band as usize];
                        car.tune(band, freq_khz);
                        station = Some((freq_khz, 1));
                    }
                    12 => {
                        let (freq_khz, channel) = (98_700, 1 + next(3) as u8);
                        let tune = HdRadioCommand::Tune { freq_khz, channel };
                        assert_eq!(car.hd(tune), AckStatus::Ok);
                        band = RadioBand::Fm;
                        station = Some((freq_khz, channel));
                    }
                    3 => {
                        assert_eq!(car.cmd(HalCommand::SeekRadio { up: true }), AckStatus::Ok);
                        station = None;
                    }
                    4 => {
                        nav = !nav;
                        car.focus(AudioStream::Nav, nav);
                    }
                    5 => {
                        voice = !voice;
                        car.focus(AudioStream::Voice, voice);
                    }
                    6 => {
                        call = !call;
                        car.focus(AudioStream::Call, call);
                    }
                    7 => car.feedback.drop_selects = next(3),
                    8 => {
                        let active = next(2) == 0;
                        let hold = HalCommand::SetVolumeHudHold { active };
                        assert_eq!(car.cmd(hold), AckStatus::Ok);
                    }
                    _ => car.ignition_cycle(),
                }
                let pause = u64::from(next(40)) * 10;
                car.run(pause);
            }
            let release = HalCommand::SetVolumeHudHold { active: false };
            assert_eq!(car.cmd(release), AckStatus::Ok);
            car.settle();
            pulled(car.now, &mut pulled_ms, &mut source);
            car.settle();
            let want = expected_source(bose, call, voice, source, band);
            let at = format!("seed={seed} burst={burst} {source:?} {band:?} call={call}");
            assert_eq!(car.input, want, "{at}");
            if let (true, Some(station)) = (want == band_src(band), station) {
                assert_eq!(car.stations[band as usize], station, "{at}");
            }
            let interrupt = nav && !voice && !call && (bose || source != MediaSource::Guest);
            assert_eq!(car.nav_interrupt, interrupt, "{at}");
            assert_eq!(car.shows_tuner(), source == MediaSource::Tuner, "{at}");
            assert_eq!(car.shows_disc(), source == MediaSource::Disc, "{at}");
            let aux = (source == MediaSource::Aux, plugged_in);
            assert_eq!(car.shows_aux(), aux, "{at}");
        }
    }
}

struct SelectFeedback {
    /// Whether the amplifier reports its active source (`0x019D`) after a select.
    answers: bool,
    /// How many of the next mute-bracketed selects the amplifier misses.
    drop_selects: u32,
    missed_select: bool,
}

fn expected_source(
    bose: bool,
    call: bool,
    voice: bool,
    source: MediaSource,
    band: RadioBand,
) -> u8 {
    match (bose, call, voice) {
        (true, true, _) => AUDIO_SRC_BTHF,
        (true, false, true) => AUDIO_SRC_RINGTONE_PROMPT,
        (false, true, _) | (false, _, true) => AUDIO_SRC_CMUMEDIA,
        _ if source == MediaSource::Tuner => band_src(band),
        _ if source == MediaSource::Disc => AUDIO_SRC_CD,
        _ if source == MediaSource::Aux => AUDIO_SRC_AUX,
        _ => AUDIO_SRC_CMUMEDIA,
    }
}
fn sequence(seed: u32) -> impl FnMut(u32) -> u32 {
    let mut rng = seed.wrapping_mul(0x9E37_79B9) | 1;
    move |n: u32| {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng % n
    }
}
