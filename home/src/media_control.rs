//! The rules for controlling a TV over the local network, and for a video feed session one device owns.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::home::{alias_key, FILLER_WORDS};
use crate::py;

#[path = "media_control_feeds.rs"]
mod feeds;

pub use feeds::{
    ApprovedFeedPolicy, FeedSessionManager, FeedState, OwnedFeedSession, VULPINE_SESSION_OWNER,
};

pub const WOL_MAGIC_PACKET_LEN: usize = 102;
pub const DEFAULT_MAX_VOLUME: u8 = 100;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TvProtocol {
    SamsungLocal,
    AirPlayReceiver,
    Unproven(String),
}

impl TvProtocol {
    pub fn is_proven(&self) -> bool {
        matches!(self, Self::SamsungLocal | Self::AirPlayReceiver)
    }

    pub fn as_label(&self) -> &str {
        match self {
            Self::SamsungLocal => "samsung_local",
            Self::AirPlayReceiver => "airplay_receiver",
            Self::Unproven(name) => name.as_str(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TvRemoteKey {
    Play,
    Pause,
    Stop,
    Mute,
    VolumeUp,
    VolumeDown,
    ChannelUp,
    ChannelDown,
    Home,
    Back,
    Source,
}

impl TvRemoteKey {
    pub const ALL: [Self; 11] = [
        Self::Play,
        Self::Pause,
        Self::Stop,
        Self::Mute,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::ChannelUp,
        Self::ChannelDown,
        Self::Home,
        Self::Back,
        Self::Source,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Stop => "stop",
            Self::Mute => "mute",
            Self::VolumeUp => "volume_up",
            Self::VolumeDown => "volume_down",
            Self::ChannelUp => "channel_up",
            Self::ChannelDown => "channel_down",
            Self::Home => "home",
            Self::Back => "back",
            Self::Source => "source",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TvActionKind {
    GetStatus,
    ListFeeds,
    PowerOn,
    PowerOff,
    SetInput,
    SetVolume,
    Mute,
    StartFeed,
    StopFeed,
    PressKey,
}

impl TvActionKind {
    pub fn is_mutating(self) -> bool {
        !matches!(self, Self::GetStatus | Self::ListFeeds)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TvCommand {
    GetStatus,
    ListFeeds,
    PowerOn,
    PowerOff,
    SetInput { input: String },
    SetVolume { level: u8 },
    Mute { muted: bool },
    StartFeed { uri: String },
    StopFeed { session_id: String },
    PressKey { key: TvRemoteKey },
}

impl TvCommand {
    pub fn action_kind(&self) -> TvActionKind {
        match self {
            Self::GetStatus => TvActionKind::GetStatus,
            Self::ListFeeds => TvActionKind::ListFeeds,
            Self::PowerOn => TvActionKind::PowerOn,
            Self::PowerOff => TvActionKind::PowerOff,
            Self::SetInput { .. } => TvActionKind::SetInput,
            Self::SetVolume { .. } => TvActionKind::SetVolume,
            Self::Mute { .. } => TvActionKind::Mute,
            Self::StartFeed { .. } => TvActionKind::StartFeed,
            Self::StopFeed { .. } => TvActionKind::StopFeed,
            Self::PressKey { .. } => TvActionKind::PressKey,
        }
    }

    pub fn is_mutating(&self) -> bool {
        self.action_kind().is_mutating()
    }

    pub fn target_binding(&self) -> String {
        match self {
            Self::GetStatus => "status".to_string(),
            Self::ListFeeds => "feeds".to_string(),
            Self::PowerOn => "power:on".to_string(),
            Self::PowerOff => "power:off".to_string(),
            Self::SetInput { input } => format!("input:{}", input.trim()),
            Self::SetVolume { level } => format!("volume:{level}"),
            Self::Mute { muted } => if *muted { "mute:on" } else { "mute:off" }.to_string(),
            Self::StartFeed { uri } => format!("feed:start:{}", uri.trim()),
            Self::StopFeed { session_id } => format!("feed:stop:{}", session_id.trim()),
            Self::PressKey { key } => format!("key:{}", key.as_str()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaControlError {
    DuplicateDeviceId(String),
    InvalidDeviceId(String),
    DeviceNotFound(String),
    AmbiguousDevice {
        query: String,
        candidates: Vec<String>,
    },
    UnprovenProtocol {
        device_id: String,
        protocol: String,
    },
    UnenrolledHost {
        device_id: String,
    },
    MissingClientKey {
        device_id: String,
    },
    UnenrolledMac {
        device_id: String,
    },
    WolDisabled {
        device_id: String,
    },
    InvalidWolMac {
        reason: &'static str,
    },
    KeyNotEnrolled {
        device_id: String,
        key: TvRemoteKey,
    },
    InputNotAllowed {
        device_id: String,
        input: String,
    },
    VolumeExceedsLimit {
        device_id: String,
        requested: u8,
        max_volume: u8,
    },
    ApprovalRequired {
        device_id: String,
        action: TvActionKind,
    },
    InvalidApprovalToken(&'static str),
    ApprovalTokenExpired {
        token_id: String,
        now_ms: u64,
        expires_at_ms: u64,
    },
    ApprovalTokenNotYetValid {
        token_id: String,
        now_ms: u64,
        issued_at_ms: u64,
    },
    ApprovalTokenReplayed {
        token_id: String,
    },
    ApprovalDeviceMismatch {
        expected: String,
        actual: String,
    },
    ApprovalActionMismatch {
        expected: TvActionKind,
        actual: TvActionKind,
    },
    ApprovalTargetMismatch {
        expected: String,
        actual: String,
    },
    EnrollmentChangedAfterApproval {
        device_id: String,
        expected_revision: u64,
        current_revision: u64,
    },
    UnapprovedFeedUri {
        reason: &'static str,
    },
    SessionNotFound {
        session_id: String,
    },
    SessionDeviceMismatch {
        session_id: String,
        expected_device: String,
        actual_device: String,
    },
    ForeignSessionActive {
        device_id: String,
        session_id: String,
        owner: String,
    },
    ForeignSessionOwnership {
        session_id: String,
        owner: String,
    },
    InvalidFeedTransition {
        session_id: String,
        from: FeedState,
        to: FeedState,
    },
}

impl fmt::Display for MediaControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for MediaControlError {}

#[derive(Clone, PartialEq, Eq)]
pub struct EnrolledTvDevice {
    pub device_id: String,
    pub room: String,
    pub label: String,
    pub aliases: Vec<String>,
    pub protocol: TvProtocol,
    pub hardware_verified: bool,
    pub host: String,
    pub client_key: Option<String>,
    pub wol_enabled: bool,
    pub wol_mac: Option<[u8; 6]>,
    pub enrolled_keys: BTreeSet<TvRemoteKey>,
    pub enrolled_inputs: BTreeSet<String>,
    pub max_volume: u8,
    pub enrollment_revision: u64,
}

impl fmt::Debug for EnrolledTvDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print client_key material.
        f.debug_struct("EnrolledTvDevice")
            .field("device_id", &self.device_id)
            .field("room", &self.room)
            .field("label", &self.label)
            .field("protocol", &self.protocol)
            .field("hardware_verified", &self.hardware_verified)
            .field("host", &self.host)
            .field("client_key_enrolled", &self.has_client_key())
            .field("wol_enabled", &self.wol_enabled)
            .field("wol_mac", &self.wol_mac)
            .field("max_volume", &self.max_volume)
            .field("enrollment_revision", &self.enrollment_revision)
            .finish()
    }
}

impl EnrolledTvDevice {
    pub fn has_client_key(&self) -> bool {
        self.client_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
    }

    pub fn has_enrolled_host(&self) -> bool {
        let host = self.host.trim();
        !host.is_empty()
            && !host
                .chars()
                .any(|c| c.is_ascii_whitespace() || c.is_control() || c == '/')
    }

    pub fn validate_enrollment(&self) -> Result<(), MediaControlError> {
        if !self.protocol.is_proven() && !self.hardware_verified {
            return Err(MediaControlError::UnprovenProtocol {
                device_id: self.device_id.clone(),
                protocol: self.protocol.as_label().to_string(),
            });
        }
        if !self.has_enrolled_host() {
            return Err(MediaControlError::UnenrolledHost {
                device_id: self.device_id.clone(),
            });
        }
        if !self.has_client_key() {
            return Err(MediaControlError::MissingClientKey {
                device_id: self.device_id.clone(),
            });
        }
        if let Some(mac) = self.wol_mac {
            validate_wol_mac(mac)?;
        }
        Ok(())
    }

    fn haystack_words(&self) -> BTreeSet<String> {
        let mut words = BTreeSet::new();
        for text in [
            self.device_id.replace(['/', '-', '_'], " "),
            self.room.clone(),
            self.label.clone(),
        ]
        .into_iter()
        .chain(self.aliases.iter().cloned())
        {
            for word in alias_key(&text).split_whitespace() {
                words.insert(word.to_string());
            }
        }
        words.insert("tv".to_string());
        words.insert("television".to_string());
        words
    }
}

fn canonical_device_id(raw: &str) -> String {
    py::lower(&py::strip(raw)).replace('_', "-")
}

fn query_tokens(raw: &str) -> Vec<String> {
    alias_key(raw)
        .split_whitespace()
        .filter(|w| !w.is_empty() && !FILLER_WORDS.contains(w))
        .map(str::to_string)
        .collect()
}

fn settle_unique<'a>(
    query: &str,
    hits: Vec<&'a EnrolledTvDevice>,
) -> Option<Result<&'a EnrolledTvDevice, MediaControlError>> {
    match hits.len() {
        0 => None,
        1 => Some(Ok(hits[0])),
        _ => Some(Err(MediaControlError::AmbiguousDevice {
            query: query.to_string(),
            candidates: hits.into_iter().map(|d| d.device_id.clone()).collect(),
        })),
    }
}

#[derive(Debug, Default, Clone)]
pub struct TvEnrollmentRegistry {
    devices: BTreeMap<String, EnrolledTvDevice>,
}

impl TvEnrollmentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enroll(&mut self, mut device: EnrolledTvDevice) -> Result<(), MediaControlError> {
        let id = canonical_device_id(&device.device_id);
        if id.is_empty() {
            return Err(MediaControlError::InvalidDeviceId(device.device_id));
        }
        device.device_id = id.clone();
        if self.devices.contains_key(&id) {
            return Err(MediaControlError::DuplicateDeviceId(id));
        }
        device.validate_enrollment()?;
        self.devices.insert(id, device);
        Ok(())
    }

    pub fn insert_unchecked(
        &mut self,
        mut device: EnrolledTvDevice,
    ) -> Result<(), MediaControlError> {
        let id = canonical_device_id(&device.device_id);
        if id.is_empty() {
            return Err(MediaControlError::InvalidDeviceId(device.device_id));
        }
        device.device_id = id.clone();
        if self.devices.contains_key(&id) {
            return Err(MediaControlError::DuplicateDeviceId(id));
        }
        self.devices.insert(id, device);
        Ok(())
    }

    pub fn get(&self, device_id: &str) -> Option<&EnrolledTvDevice> {
        self.devices.get(&canonical_device_id(device_id))
    }

    pub fn get_mut(&mut self, device_id: &str) -> Option<&mut EnrolledTvDevice> {
        self.devices.get_mut(&canonical_device_id(device_id))
    }

    pub fn contains_host(&self, host: &str) -> bool {
        let needle = py::lower(&py::strip(host));
        !needle.is_empty()
            && self
                .devices
                .values()
                .any(|d| d.has_enrolled_host() && py::lower(&py::strip(&d.host)) == needle)
    }

    pub fn contains_mac(&self, mac: [u8; 6]) -> bool {
        validate_wol_mac(mac).is_ok() && self.devices.values().any(|d| d.wol_mac == Some(mac))
    }

    pub fn resolve(&self, query: &str) -> Result<&EnrolledTvDevice, MediaControlError> {
        let id_key = canonical_device_id(query);
        if let Some(dev) = self.devices.get(&id_key) {
            return Ok(dev);
        }
        let spoken = alias_key(query);
        if spoken.is_empty() {
            return Err(MediaControlError::DeviceNotFound(query.to_string()));
        }
        let alias_hits: Vec<_> = self
            .devices
            .values()
            .filter(|d| d.aliases.iter().any(|a| alias_key(a) == spoken))
            .collect();
        if let Some(res) = settle_unique(query, alias_hits) {
            return res;
        }
        let room_hits: Vec<_> = self
            .devices
            .values()
            .filter(|d| alias_key(&d.room) == spoken)
            .collect();
        if let Some(res) = settle_unique(query, room_hits) {
            return res;
        }
        let tokens = query_tokens(query);
        if tokens.is_empty() {
            return Err(MediaControlError::DeviceNotFound(query.to_string()));
        }
        let word_hits: Vec<_> = self
            .devices
            .values()
            .filter(|d| {
                let hay = d.haystack_words();
                tokens.iter().all(|t| hay.contains(t))
            })
            .collect();
        settle_unique(query, word_hits)
            .unwrap_or_else(|| Err(MediaControlError::DeviceNotFound(query.to_string())))
    }

    pub fn build_enrolled_wol_packet(
        &self,
        device_id: &str,
    ) -> Result<WolMagicPacket, MediaControlError> {
        let device = self
            .get(device_id)
            .ok_or_else(|| MediaControlError::DeviceNotFound(device_id.to_string()))?;
        device.validate_enrollment()?;
        if !device.wol_enabled {
            return Err(MediaControlError::WolDisabled {
                device_id: device.device_id.clone(),
            });
        }
        let mac = device
            .wol_mac
            .ok_or_else(|| MediaControlError::UnenrolledMac {
                device_id: device.device_id.clone(),
            })?;
        WolMagicPacket::for_mac(mac)
    }
}

pub fn validate_wol_mac(mac: [u8; 6]) -> Result<(), MediaControlError> {
    if mac == [0u8; 6] {
        return Err(MediaControlError::InvalidWolMac {
            reason: "zero mac address is refused",
        });
    }
    if mac == [0xffu8; 6] {
        return Err(MediaControlError::InvalidWolMac {
            reason: "broadcast mac address is refused",
        });
    }
    if (mac[0] & 0x01) != 0 {
        return Err(MediaControlError::InvalidWolMac {
            reason: "multicast mac address is refused",
        });
    }
    Ok(())
}

pub fn parse_mac(raw: &str) -> Result<[u8; 6], MediaControlError> {
    let parts: Vec<&str> = raw.trim().split(':').collect();
    if parts.len() != 6 || parts.iter().any(|p| p.len() != 2) {
        return Err(MediaControlError::InvalidWolMac {
            reason: "mac must be six colon-separated hex octets",
        });
    }
    let mut mac = [0u8; 6];
    for (idx, part) in parts.iter().enumerate() {
        mac[idx] =
            u8::from_str_radix(part, 16).map_err(|_not_hex| MediaControlError::InvalidWolMac {
                reason: "mac contains non-hex octet",
            })?;
    }
    validate_wol_mac(mac)?;
    Ok(mac)
}

pub fn build_wol_magic_packet(
    mac: [u8; 6],
) -> Result<[u8; WOL_MAGIC_PACKET_LEN], MediaControlError> {
    validate_wol_mac(mac)?;
    let mut packet = [0u8; WOL_MAGIC_PACKET_LEN];
    packet[..6].fill(0xff);
    for repeat in 0..16 {
        let start = 6 + repeat * 6;
        packet[start..start + 6].copy_from_slice(&mac);
    }
    Ok(packet)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WolMagicPacket([u8; WOL_MAGIC_PACKET_LEN]);

impl WolMagicPacket {
    pub fn for_mac(mac: [u8; 6]) -> Result<Self, MediaControlError> {
        Ok(Self(build_wol_magic_packet(mac)?))
    }

    pub fn as_bytes(&self) -> &[u8; WOL_MAGIC_PACKET_LEN] {
        &self.0
    }

    pub fn into_bytes(self) -> [u8; WOL_MAGIC_PACKET_LEN] {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteApprovalToken {
    pub token_id: String,
    pub device_id: String,
    pub action_kind: TvActionKind,
    pub target: String,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    pub enrollment_revision: Option<u64>,
    pub allow_foreign_session_override: bool,
}

impl WriteApprovalToken {
    pub fn for_command(
        token_id: impl Into<String>,
        device_id: impl Into<String>,
        command: &TvCommand,
        issued_at_ms: u64,
        expires_at_ms: u64,
    ) -> Self {
        Self {
            token_id: token_id.into(),
            device_id: canonical_device_id(&device_id.into()),
            action_kind: command.action_kind(),
            target: command.target_binding(),
            issued_at_ms,
            expires_at_ms,
            enrollment_revision: None,
            allow_foreign_session_override: false,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct WriteApprovalTracker {
    consumed_ids: BTreeSet<String>,
}

impl WriteApprovalTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn verify(
        &self,
        token: &WriteApprovalToken,
        device: &EnrolledTvDevice,
        command: &TvCommand,
        now_ms: u64,
    ) -> Result<(), MediaControlError> {
        let token_id = token.token_id.trim();
        if token_id.is_empty() {
            return Err(MediaControlError::InvalidApprovalToken(
                "token_id must not be empty",
            ));
        }
        if token.expires_at_ms <= token.issued_at_ms {
            return Err(MediaControlError::InvalidApprovalToken(
                "expires_at_ms must be after issued_at_ms",
            ));
        }
        if self.consumed_ids.contains(token_id) {
            return Err(MediaControlError::ApprovalTokenReplayed {
                token_id: token_id.to_string(),
            });
        }
        if now_ms < token.issued_at_ms {
            return Err(MediaControlError::ApprovalTokenNotYetValid {
                token_id: token_id.to_string(),
                now_ms,
                issued_at_ms: token.issued_at_ms,
            });
        }
        if now_ms >= token.expires_at_ms {
            return Err(MediaControlError::ApprovalTokenExpired {
                token_id: token_id.to_string(),
                now_ms,
                expires_at_ms: token.expires_at_ms,
            });
        }
        let token_device = canonical_device_id(&token.device_id);
        if token_device != device.device_id {
            return Err(MediaControlError::ApprovalDeviceMismatch {
                expected: device.device_id.clone(),
                actual: token_device,
            });
        }
        if token.action_kind != command.action_kind() {
            return Err(MediaControlError::ApprovalActionMismatch {
                expected: command.action_kind(),
                actual: token.action_kind,
            });
        }
        let expected_target = command.target_binding();
        if token.target != expected_target {
            return Err(MediaControlError::ApprovalTargetMismatch {
                expected: expected_target,
                actual: token.target.clone(),
            });
        }
        if let Some(expected_rev) = token.enrollment_revision {
            if expected_rev != device.enrollment_revision {
                return Err(MediaControlError::EnrollmentChangedAfterApproval {
                    device_id: device.device_id.clone(),
                    expected_revision: expected_rev,
                    current_revision: device.enrollment_revision,
                });
            }
        }
        Ok(())
    }

    pub fn consume(&mut self, token: &WriteApprovalToken) -> Result<(), MediaControlError> {
        let token_id = token.token_id.trim();
        if !self.consumed_ids.insert(token_id.to_string()) {
            return Err(MediaControlError::ApprovalTokenReplayed {
                token_id: token_id.to_string(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TvExecutionPlan {
    StatusQuery {
        device_id: String,
        host: String,
        protocol: TvProtocol,
        active_feed: Option<OwnedFeedSession>,
    },
    FeedsListed {
        device_id: String,
        sessions: Vec<OwnedFeedSession>,
    },
    WakeOnLan {
        device_id: String,
        host: String,
        mac: [u8; 6],
        packet: WolMagicPacket,
    },
    PowerOff {
        device_id: String,
        host: String,
        protocol: TvProtocol,
    },
    InputSelected {
        device_id: String,
        host: String,
        input: String,
    },
    VolumeSet {
        device_id: String,
        host: String,
        level: u8,
    },
    MuteSet {
        device_id: String,
        host: String,
        muted: bool,
    },
    KeyPressed {
        device_id: String,
        host: String,
        key: TvRemoteKey,
    },
    FeedCastStarted {
        device_id: String,
        host: String,
        session: OwnedFeedSession,
    },
    FeedStopped {
        device_id: String,
        host: String,
        session: OwnedFeedSession,
    },
}

#[derive(Debug, Clone)]
pub struct TvControlEngine {
    pub registry: TvEnrollmentRegistry,
    pub approvals: WriteApprovalTracker,
    pub feeds: FeedSessionManager,
}

impl TvControlEngine {
    pub fn new(registry: TvEnrollmentRegistry, feeds: FeedSessionManager) -> Self {
        Self {
            registry,
            approvals: WriteApprovalTracker::new(),
            feeds,
        }
    }

    pub fn execute(
        &mut self,
        query: &str,
        command: TvCommand,
        approval: Option<&WriteApprovalToken>,
        now_ms: u64,
    ) -> Result<TvExecutionPlan, MediaControlError> {
        let device = self.registry.resolve(query)?.clone();
        device.validate_enrollment()?;

        if !command.is_mutating() {
            return match command {
                TvCommand::GetStatus => Ok(TvExecutionPlan::StatusQuery {
                    active_feed: self
                        .feeds
                        .active_session_for_device(&device.device_id)
                        .cloned(),
                    device_id: device.device_id,
                    host: device.host,
                    protocol: device.protocol,
                }),
                TvCommand::ListFeeds => Ok(TvExecutionPlan::FeedsListed {
                    sessions: self.feeds.list_sessions(Some(&device.device_id)),
                    device_id: device.device_id,
                }),
                _ => unreachable!("non-mutating command matched"),
            };
        }

        let token = approval.ok_or_else(|| MediaControlError::ApprovalRequired {
            device_id: device.device_id.clone(),
            action: command.action_kind(),
        })?;
        self.approvals.verify(token, &device, &command, now_ms)?;

        let plan = self.plan_mutation(&device, &command, token, now_ms)?;
        self.approvals.consume(token)?;
        Ok(plan)
    }

    fn plan_mutation(
        &mut self,
        device: &EnrolledTvDevice,
        command: &TvCommand,
        token: &WriteApprovalToken,
        now_ms: u64,
    ) -> Result<TvExecutionPlan, MediaControlError> {
        let device_id = device.device_id.clone();
        let host = device.host.clone();
        match command {
            TvCommand::PowerOn => {
                let packet = self.registry.build_enrolled_wol_packet(&device_id)?;
                let mac = device
                    .wol_mac
                    .ok_or_else(|| MediaControlError::UnenrolledMac {
                        device_id: device_id.clone(),
                    })?;
                Ok(TvExecutionPlan::WakeOnLan {
                    device_id,
                    host,
                    mac,
                    packet,
                })
            }
            TvCommand::PowerOff => Ok(TvExecutionPlan::PowerOff {
                device_id,
                host,
                protocol: device.protocol.clone(),
            }),
            TvCommand::SetInput { input } => {
                let trimmed = input.trim();
                if trimmed.is_empty()
                    || (!device.enrolled_inputs.is_empty()
                        && !device.enrolled_inputs.contains(trimmed))
                {
                    return Err(MediaControlError::InputNotAllowed {
                        device_id,
                        input: trimmed.to_string(),
                    });
                }
                Ok(TvExecutionPlan::InputSelected {
                    device_id,
                    host,
                    input: trimmed.to_string(),
                })
            }
            TvCommand::SetVolume { level } => {
                let ceiling = device.max_volume.min(DEFAULT_MAX_VOLUME);
                if *level > ceiling {
                    return Err(MediaControlError::VolumeExceedsLimit {
                        device_id,
                        requested: *level,
                        max_volume: ceiling,
                    });
                }
                Ok(TvExecutionPlan::VolumeSet {
                    device_id,
                    host,
                    level: *level,
                })
            }
            TvCommand::Mute { muted } => Ok(TvExecutionPlan::MuteSet {
                device_id,
                host,
                muted: *muted,
            }),
            TvCommand::PressKey { key } => {
                if !device.enrolled_keys.contains(key) {
                    return Err(MediaControlError::KeyNotEnrolled {
                        device_id,
                        key: *key,
                    });
                }
                Ok(TvExecutionPlan::KeyPressed {
                    device_id,
                    host,
                    key: *key,
                })
            }
            TvCommand::StartFeed { uri } => {
                let session = self.feeds.start_feed(
                    &device_id,
                    uri,
                    token.allow_foreign_session_override,
                    now_ms,
                )?;
                Ok(TvExecutionPlan::FeedCastStarted {
                    device_id,
                    host,
                    session,
                })
            }
            TvCommand::StopFeed { session_id } => {
                let session = self.feeds.stop_feed(
                    &device_id,
                    session_id.trim(),
                    token.allow_foreign_session_override,
                    now_ms,
                )?;
                Ok(TvExecutionPlan::FeedStopped {
                    device_id,
                    host,
                    session,
                })
            }
            TvCommand::GetStatus | TvCommand::ListFeeds => {
                unreachable!("mutating command matched")
            }
        }
    }
}

#[cfg(test)]
#[path = "media_control_tests.rs"]
mod tests;
