// SPDX-License-Identifier: GPL-3.0-or-later
//! The car's built-in CD drive on `/run/mzd/hal.sock`: `EvtDisc`, `EvtDiscNames`, `EvtDiscList` and
//! `CmdDisc` (`docs/PROTOCOL_V1.md` §6.16).
//!
//! The drive reads audio CDs and CDs with MP3/WMA/AAC files by itself and feeds the amplifier
//! directly: a Guest sends commands and shows what the drive reports. To hear the disc, choose
//! [`MediaSource::Disc`](crate::hal::MediaSource::Disc) as well.

use crate::hal::{tlv_tags, AckStatus, ProtocolError};
use crate::tlv::{push_tlv_str, tlv_as_str, TlvIter};

/// What the drive is doing with its slot.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DiscDrive {
    /// The drive has not answered since the ignition came on; the car may not have one.
    #[default]
    NoAnswer = 0,
    /// No disc, or one that was pushed out and not taken yet.
    Empty = 1,
    /// A disc is being pulled in or read.
    Loading = 2,
    /// A disc can be played.
    Ready = 3,
    Ejecting = 4,
    /// The disc cannot be played; see [`DiscState::fault`].
    Fault = 5,
}

impl TryFrom<u8> for DiscDrive {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::NoAnswer),
            1 => Ok(Self::Empty),
            2 => Ok(Self::Loading),
            3 => Ok(Self::Ready),
            4 => Ok(Self::Ejecting),
            5 => Ok(Self::Fault),
            other => Err(other),
        }
    }
}

/// Why the drive is in [`DiscDrive::Fault`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DiscFault {
    #[default]
    None = 0,
    /// Loading or reading failed.
    Unreadable = 1,
    /// Not an audio CD or a CD with playable files.
    Unsupported = 2,
    TooHot = 3,
    Other = 4,
}

impl TryFrom<u8> for DiscFault {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Unreadable),
            2 => Ok(Self::Unsupported),
            3 => Ok(Self::TooHot),
            4 => Ok(Self::Other),
            other => Err(other),
        }
    }
}

/// Kind of disc in the drive.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DiscKind {
    #[default]
    Unknown = 0,
    /// Audio CD: numbered tracks, no folders.
    Audio = 1,
    /// CD with MP3/WMA/AAC files in folders.
    Data = 2,
}

impl TryFrom<u8> for DiscKind {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Audio),
            2 => Ok(Self::Data),
            other => Err(other),
        }
    }
}

/// What the drive does with the disc; [`DiscPlayback::Stopped`] unless it is [`DiscDrive::Ready`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DiscPlayback {
    #[default]
    Stopped = 0,
    Playing = 1,
    Paused = 2,
    FastForward = 3,
    Rewind = 4,
}

impl TryFrom<u8> for DiscPlayback {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Stopped),
            1 => Ok(Self::Playing),
            2 => Ok(Self::Paused),
            3 => Ok(Self::FastForward),
            4 => Ok(Self::Rewind),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DiscRepeat {
    #[default]
    Off = 0,
    Track = 1,
    /// Data discs only.
    Folder = 2,
}

impl TryFrom<u8> for DiscRepeat {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Off),
            1 => Ok(Self::Track),
            2 => Ok(Self::Folder),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DiscShuffle {
    #[default]
    Off = 0,
    /// Data discs only.
    Folder = 1,
    Disc = 2,
}

impl TryFrom<u8> for DiscShuffle {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Off),
            1 => Ok(Self::Folder),
            2 => Ok(Self::Disc),
            other => Err(other),
        }
    }
}

/// Everything the drive reports about itself and the playing track (`EvtDisc`).
///
/// Sent on every change (once a second while a track plays) and before the `Ack` of a
/// `CmdGuestReady` that carries [`GUEST_CAP_DISC`](crate::hal::GUEST_CAP_DISC).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiscState {
    pub drive: DiscDrive,
    pub fault: DiscFault,
    pub kind: DiscKind,
    pub playback: DiscPlayback,
    pub repeat: DiscRepeat,
    pub shuffle: DiscShuffle,
    /// Playing track from 1, counted inside the playing folder on a data disc (`0` = not known).
    pub track: u16,
    /// Tracks on an audio disc, files in the playing folder of a data disc (`0` = not known).
    pub tracks: u16,
    /// The drive's number of the playing folder on a data disc.
    pub folder: Option<u16>,
    pub elapsed_s: u32,
}

/// Names the drive reads from the disc (`EvtDiscNames`); each event replaces all four.
///
/// Many discs have none, and names of a new track arrive a moment after its [`DiscState`]. They are
/// written by whoever made the disc: `mzdd` removes control characters and limits their length.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscNames {
    pub disc: Option<String>,
    pub folder: Option<String>,
    pub track: Option<String>,
    pub artist: Option<String>,
}

/// One folder of a data disc, delivered as a series of events (`EvtDiscList`).
///
/// The first event of a listing has no `entry`; one event per folder and then one per file follow.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscList {
    /// Names this listing in [`DiscCommand`]; `0` = the drive did not answer the request.
    ///
    /// Only the latest listing can be used, and only until the drive moves on to another folder.
    pub id: u8,
    /// The top folder of the disc, which has no parent.
    pub is_root: bool,
    /// The drive's number of this folder; equal to [`DiscState::folder`] if it is the playing one.
    pub folder: u16,
    /// Folders inside this folder.
    pub folders: u16,
    /// Files inside this folder.
    pub tracks: u16,
    pub entry: Option<DiscEntry>,
}

/// One line of a [`DiscList`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscEntry {
    pub kind: DiscEntryKind,
    /// From 1, counted separately for folders and files.
    pub index: u16,
    /// Empty if the drive sent no name that can be read.
    pub name: String,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscEntryKind {
    Folder = 1,
    Track = 2,
}

/// A request to the drive (`CmdDisc`).
///
/// `Ok` means that the request was sent; the result shows in [`DiscState`]. What the drive cannot do
/// at the moment is rejected with `BlockedByInterlock`, a number it cannot know with `InvalidValue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscCommand {
    /// Start or resume; also ends [`DiscCommand::FastForward`] and [`DiscCommand::Rewind`].
    Play,
    Pause,
    Next,
    /// Back to the start of the track, or to the track before if it has only just begun.
    Previous,
    /// Runs until [`DiscCommand::Play`].
    FastForward,
    /// Runs until [`DiscCommand::Play`].
    Rewind,
    Eject,
    SetRepeat(DiscRepeat),
    SetShuffle(DiscShuffle),
    /// Play a file of a listed folder, or a track of an audio disc (`list` = 0).
    PlayTrack {
        list: u8,
        track: u16,
    },
    /// List the playing folder.
    ListPlaying,
    /// List the top folder of the disc.
    ListRoot,
    /// List the folder above a listed one.
    ListParent {
        list: u8,
    },
    /// List a folder inside a listed one, by its [`DiscEntry::index`].
    ListFolder {
        list: u8,
        folder: u16,
    },
}

impl DiscCommand {
    /// Whether the drive can do this now; `list` is the listing in use, if any.
    ///
    /// `mzdd` and the simulator decide with it. A Guest can use it to grey out its buttons.
    pub fn check(
        self,
        state: &DiscState,
        list: Option<&DiscList>,
    ) -> Result<(), (AckStatus, &'static str)> {
        let blocked = |why| Err((AckStatus::BlockedByInterlock, why));
        let invalid = |why| Err((AckStatus::InvalidValue, why));
        match state.drive {
            DiscDrive::NoAnswer => return blocked("the CD drive does not answer"),
            DiscDrive::Empty => return blocked("no disc"),
            DiscDrive::Ejecting => return blocked("the disc is being ejected"),
            DiscDrive::Loading | DiscDrive::Fault if self != Self::Eject => {
                return blocked("the disc cannot be played")
            }
            _ => {}
        }
        let has_folders = state.kind == DiscKind::Data;
        let searching = matches!(
            state.playback,
            DiscPlayback::FastForward | DiscPlayback::Rewind
        );
        let listed = |id: u8| list.filter(|l| has_folders && id != 0 && l.id == id);
        match self {
            Self::Next | Self::Previous | Self::SetRepeat(_) | Self::SetShuffle(_) if searching => {
                blocked("fast forward or rewind is running")
            }
            Self::SetRepeat(DiscRepeat::Folder) | Self::SetShuffle(DiscShuffle::Folder)
                if !has_folders =>
            {
                invalid("this disc has no folders")
            }
            Self::PlayTrack { list: id, track } => {
                let tracks = match listed(id) {
                    Some(l) => l.tracks,
                    None if has_folders || id != 0 => return invalid("unknown listing"),
                    None if state.tracks == 0 => MAX_AUDIO_TRACKS,
                    None => state.tracks,
                };
                if (1..=tracks).contains(&track) {
                    Ok(())
                } else {
                    invalid("no such track")
                }
            }
            Self::ListPlaying | Self::ListRoot if !has_folders => {
                blocked("this disc has no folders")
            }
            Self::ListParent { list: id } => match listed(id) {
                None => invalid("unknown listing"),
                Some(l) if l.is_root => invalid("the top folder has no parent"),
                Some(_) => Ok(()),
            },
            Self::ListFolder { list: id, folder } => match listed(id) {
                None => invalid("unknown listing"),
                Some(l) if (1..=l.folders).contains(&folder) => Ok(()),
                Some(_) => invalid("no such folder"),
            },
            _ => Ok(()),
        }
    }
}

/// What the simulator's drive is made to do (`CmdSimInject`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimDisc {
    Insert(DiscKind),
    Eject,
    Fault(DiscFault),
}

/// An audio CD cannot have more.
const MAX_AUDIO_TRACKS: u16 = 99;
const NO_FOLDER: u16 = 0xFFFF;
const LIST_FLAG_ROOT: u8 = 1 << 0;

fn u16_at(p: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([p[off], p[off + 1]])
}

pub(crate) fn encode_disc_state(s: &DiscState) -> [u8; 16] {
    let track = s.track.to_le_bytes();
    let tracks = s.tracks.to_le_bytes();
    let folder = s.folder.unwrap_or(NO_FOLDER).to_le_bytes();
    let elapsed = s.elapsed_s.to_le_bytes();
    [
        s.drive as u8,
        s.fault as u8,
        s.kind as u8,
        s.playback as u8,
        s.repeat as u8,
        s.shuffle as u8,
        track[0],
        track[1],
        tracks[0],
        tracks[1],
        folder[0],
        folder[1],
        elapsed[0],
        elapsed[1],
        elapsed[2],
        elapsed[3],
    ]
}

pub(crate) fn decode_disc_state(p: &[u8]) -> Result<DiscState, ProtocolError> {
    if p.len() < 16 {
        return Err(ProtocolError::Truncated);
    }
    let bad = |field| move |_| ProtocolError::InvalidField(field);
    let folder = u16_at(p, 10);
    Ok(DiscState {
        drive: DiscDrive::try_from(p[0]).map_err(bad("disc.drive"))?,
        fault: DiscFault::try_from(p[1]).map_err(bad("disc.fault"))?,
        kind: DiscKind::try_from(p[2]).map_err(bad("disc.kind"))?,
        playback: DiscPlayback::try_from(p[3]).map_err(bad("disc.playback"))?,
        repeat: DiscRepeat::try_from(p[4]).map_err(bad("disc.repeat"))?,
        shuffle: DiscShuffle::try_from(p[5]).map_err(bad("disc.shuffle"))?,
        track: u16_at(p, 6),
        tracks: u16_at(p, 8),
        folder: (folder != NO_FOLDER).then_some(folder),
        elapsed_s: u32::from_le_bytes([p[12], p[13], p[14], p[15]]),
    })
}

pub(crate) fn encode_disc_names(n: &DiscNames) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(64);
    for (tag, name) in [
        (tlv_tags::DISC_TITLE, &n.disc),
        (tlv_tags::DISC_FOLDER, &n.folder),
        (tlv_tags::DISC_TRACK, &n.track),
        (tlv_tags::DISC_ARTIST, &n.artist),
    ] {
        if let Some(name) = name {
            push_tlv_str(&mut p, tag, name)?;
        }
    }
    Ok(p)
}

pub(crate) fn decode_disc_names(p: &[u8]) -> Result<DiscNames, ProtocolError> {
    let mut n = DiscNames::default();
    for item in TlvIter::new(p) {
        let (tag, val) = item?;
        let slot = match tag {
            tlv_tags::DISC_TITLE => &mut n.disc,
            tlv_tags::DISC_FOLDER => &mut n.folder,
            tlv_tags::DISC_TRACK => &mut n.track,
            tlv_tags::DISC_ARTIST => &mut n.artist,
            _ => continue,
        };
        *slot = Some(tlv_as_str(val)?.to_owned());
    }
    Ok(n)
}

pub(crate) fn encode_disc_list(l: &DiscList) -> Result<Vec<u8>, ProtocolError> {
    let mut p = Vec::with_capacity(32);
    let flags = if l.is_root { LIST_FLAG_ROOT } else { 0 };
    p.extend_from_slice(&[l.id, l.entry.as_ref().map_or(0, |e| e.kind as u8), flags, 0]);
    p.extend_from_slice(&l.folder.to_le_bytes());
    p.extend_from_slice(&l.folders.to_le_bytes());
    p.extend_from_slice(&l.tracks.to_le_bytes());
    p.extend_from_slice(&l.entry.as_ref().map_or(0, |e| e.index).to_le_bytes());
    if let Some(entry) = &l.entry {
        push_tlv_str(&mut p, tlv_tags::DISC_ENTRY, &entry.name)?;
    }
    Ok(p)
}

pub(crate) fn decode_disc_list(p: &[u8]) -> Result<DiscList, ProtocolError> {
    if p.len() < 12 {
        return Err(ProtocolError::Truncated);
    }
    let kind = match p[1] {
        0 => None,
        1 => Some(DiscEntryKind::Folder),
        2 => Some(DiscEntryKind::Track),
        _ => return Err(ProtocolError::InvalidField("disc_list.entry")),
    };
    let mut name = String::new();
    for item in TlvIter::new(&p[12..]) {
        let (tag, val) = item?;
        if tag == tlv_tags::DISC_ENTRY {
            name = tlv_as_str(val)?.to_owned();
        }
    }
    Ok(DiscList {
        id: p[0],
        is_root: (p[2] & LIST_FLAG_ROOT) != 0,
        folder: u16_at(p, 4),
        folders: u16_at(p, 6),
        tracks: u16_at(p, 8),
        entry: kind.map(|kind| DiscEntry {
            kind,
            index: u16_at(p, 10),
            name,
        }),
    })
}

pub(crate) fn encode_disc_command(cmd: DiscCommand) -> [u8; 4] {
    let (op, arg, value) = match cmd {
        DiscCommand::Play => (1, 0, 0),
        DiscCommand::Pause => (2, 0, 0),
        DiscCommand::Next => (3, 0, 0),
        DiscCommand::Previous => (4, 0, 0),
        DiscCommand::FastForward => (5, 0, 0),
        DiscCommand::Rewind => (6, 0, 0),
        DiscCommand::Eject => (7, 0, 0),
        DiscCommand::SetRepeat(mode) => (8, mode as u8, 0),
        DiscCommand::SetShuffle(mode) => (9, mode as u8, 0),
        DiscCommand::PlayTrack { list, track } => (10, list, track),
        DiscCommand::ListPlaying => (11, 0, 0),
        DiscCommand::ListRoot => (12, 0, 0),
        DiscCommand::ListParent { list } => (13, list, 0),
        DiscCommand::ListFolder { list, folder } => (14, list, folder),
    };
    let value: [u8; 2] = u16::to_le_bytes(value);
    [op, arg, value[0], value[1]]
}

pub(crate) fn decode_disc_command(p: &[u8]) -> Result<DiscCommand, ProtocolError> {
    if p.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    let (arg, value) = (p[1], u16_at(p, 2));
    Ok(match p[0] {
        1 => DiscCommand::Play,
        2 => DiscCommand::Pause,
        3 => DiscCommand::Next,
        4 => DiscCommand::Previous,
        5 => DiscCommand::FastForward,
        6 => DiscCommand::Rewind,
        7 => DiscCommand::Eject,
        8 => DiscCommand::SetRepeat(
            DiscRepeat::try_from(arg).map_err(|_| ProtocolError::InvalidField("disc.repeat"))?,
        ),
        9 => DiscCommand::SetShuffle(
            DiscShuffle::try_from(arg).map_err(|_| ProtocolError::InvalidField("disc.shuffle"))?,
        ),
        10 => DiscCommand::PlayTrack {
            list: arg,
            track: value,
        },
        11 => DiscCommand::ListPlaying,
        12 => DiscCommand::ListRoot,
        13 => DiscCommand::ListParent { list: arg },
        14 => DiscCommand::ListFolder {
            list: arg,
            folder: value,
        },
        _ => return Err(ProtocolError::InvalidField("disc.op")),
    })
}

pub(crate) fn encode_sim_disc(sim: SimDisc) -> [u8; 4] {
    match sim {
        SimDisc::Insert(kind) => [1, kind as u8, 0, 0],
        SimDisc::Eject => [2, 0, 0, 0],
        SimDisc::Fault(fault) => [3, fault as u8, 0, 0],
    }
}

pub(crate) fn decode_sim_disc(p: &[u8]) -> Result<SimDisc, ProtocolError> {
    if p.len() < 4 {
        return Err(ProtocolError::Truncated);
    }
    match p[0] {
        1 => DiscKind::try_from(p[1])
            .map(SimDisc::Insert)
            .map_err(|_| ProtocolError::InvalidField("sim.disc.kind")),
        2 => Ok(SimDisc::Eject),
        3 => DiscFault::try_from(p[1])
            .map(SimDisc::Fault)
            .map_err(|_| ProtocolError::InvalidField("sim.disc.fault")),
        _ => Err(ProtocolError::InvalidField("sim.disc.op")),
    }
}

#[cfg(test)]
mod tests;
