use std::collections::{BTreeMap, BTreeSet};

use super::{canonical_device_id, MediaControlError};

pub const VULPINE_SESSION_OWNER: &str = "vulpine";

const FORBIDDEN_URI_SCHEMES: [&str; 4] = ["file", "javascript", "data", "vbscript"];
const SHELL_METACHARS: [char; 14] = [
    ';', '|', '&', '`', '$', '<', '>', '\\', '\'', '"', '(', ')', '{', '}',
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedState {
    Idle,
    CastPending,
    Playing,
    Stopped,
}

impl FeedState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::CastPending | Self::Playing)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedFeedSession {
    pub session_id: String,
    pub device_id: String,
    pub feed_uri: String,
    pub session_owner: String,
    pub state: FeedState,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
}

impl OwnedFeedSession {
    pub fn is_vulpine_owned(&self) -> bool {
        self.session_owner == VULPINE_SESSION_OWNER
    }
}

#[derive(Debug, Clone, Default)]
pub struct ApprovedFeedPolicy {
    allowed_schemes: BTreeSet<String>,
    allowed_hosts: BTreeSet<String>,
}

impl ApprovedFeedPolicy {
    pub fn with_allowed_hosts<I, S>(hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            allowed_schemes: ["https", "http"].into_iter().map(str::to_string).collect(),
            allowed_hosts: hosts
                .into_iter()
                .map(|h| h.as_ref().trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .collect(),
        }
    }

    pub fn with_allowed_schemes<I, S>(mut self, schemes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.allowed_schemes = schemes
            .into_iter()
            .map(|s| s.as_ref().trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && !FORBIDDEN_URI_SCHEMES.contains(&s.as_str()))
            .collect();
        self
    }

    pub fn validate_uri(&self, raw_uri: &str) -> Result<String, MediaControlError> {
        let bad = |reason| Err(MediaControlError::UnapprovedFeedUri { reason });
        if raw_uri.is_empty() || raw_uri != raw_uri.trim() {
            return bad("uri must be non-empty without surrounding whitespace");
        }
        if raw_uri
            .chars()
            .any(|c| c.is_ascii_whitespace() || c.is_control() || SHELL_METACHARS.contains(&c))
        {
            return bad("uri contains whitespace, control characters, or shell metacharacters");
        }
        let Some((scheme_raw, rest)) = raw_uri.split_once(':') else {
            return bad("uri is missing scheme");
        };
        let scheme = scheme_raw.to_ascii_lowercase();
        if FORBIDDEN_URI_SCHEMES.contains(&scheme.as_str()) {
            return bad("forbidden uri scheme");
        }
        if !self.allowed_schemes.contains(&scheme) {
            return bad("uri scheme is not allow-listed");
        }
        let Some(after_slashes) = rest.strip_prefix("//") else {
            return bad("uri must include authority separator");
        };
        let (authority, path_and_query) = match after_slashes.find(['/', '?', '#']) {
            Some(idx) => (&after_slashes[..idx], &after_slashes[idx..]),
            None => (after_slashes, ""),
        };
        if authority.is_empty() || authority.contains('@') {
            return bad("uri authority is empty or contains userinfo");
        }
        let host = parse_authority_host(authority)?;
        if !self.allowed_hosts.contains(&host) {
            return bad("uri host is not in allow-list");
        }
        let path_only = path_and_query.split(['?', '#']).next().unwrap_or_default();
        if path_only.split('/').any(|seg| seg == "..") {
            return bad("uri path traversal is refused");
        }
        Ok(raw_uri.to_string())
    }
}

fn parse_authority_host(authority: &str) -> Result<String, MediaControlError> {
    let bad = |reason| Err(MediaControlError::UnapprovedFeedUri { reason });
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = rest.split_once(']') else {
            return bad("unclosed ipv6 bracket in authority");
        };
        if ipv6.is_empty() {
            return bad("empty ipv6 host in authority");
        }
        if let Some(port_str) = tail.strip_prefix(':') {
            if port_str.parse::<u16>().is_err() {
                return bad("invalid port in authority");
            }
        } else if !tail.is_empty() {
            return bad("invalid suffix after ipv6 host");
        }
        return Ok(format!("[{}]", ipv6.to_ascii_lowercase()));
    }
    let (host, port_opt) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return bad("invalid host characters in authority");
    }
    if port_opt.is_some_and(|p| p.parse::<u16>().is_err()) {
        return bad("invalid port in authority");
    }
    Ok(host.to_ascii_lowercase())
}

#[derive(Debug, Clone)]
pub struct FeedSessionManager {
    policy: ApprovedFeedPolicy,
    sessions: BTreeMap<String, OwnedFeedSession>,
    next_seq: u64,
}

impl FeedSessionManager {
    pub fn new(policy: ApprovedFeedPolicy) -> Self {
        Self {
            policy,
            sessions: BTreeMap::new(),
            next_seq: 1,
        }
    }

    pub fn list_sessions(&self, device_id: Option<&str>) -> Vec<OwnedFeedSession> {
        let filter = device_id.map(canonical_device_id);
        self.sessions
            .values()
            .filter(|s| filter.as_deref().is_none_or(|id| s.device_id == id))
            .cloned()
            .collect()
    }

    pub fn get(&self, session_id: &str) -> Option<&OwnedFeedSession> {
        self.sessions.get(session_id)
    }

    pub fn active_session_for_device(&self, device_id: &str) -> Option<&OwnedFeedSession> {
        let id = canonical_device_id(device_id);
        self.sessions
            .values()
            .find(|s| s.device_id == id && s.state.is_active())
    }

    pub fn register_external_session(
        &mut self,
        session_id: impl Into<String>,
        device_id: impl Into<String>,
        owner: impl Into<String>,
        feed_uri: impl Into<String>,
        state: FeedState,
        now_ms: u64,
    ) -> OwnedFeedSession {
        let session = OwnedFeedSession {
            session_id: session_id.into(),
            device_id: canonical_device_id(&device_id.into()),
            feed_uri: feed_uri.into(),
            session_owner: owner.into(),
            state,
            started_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        self.sessions
            .insert(session.session_id.clone(), session.clone());
        session
    }

    pub fn start_feed(
        &mut self,
        device_id: &str,
        raw_uri: &str,
        allow_foreign_override: bool,
        now_ms: u64,
    ) -> Result<OwnedFeedSession, MediaControlError> {
        let approved_uri = self.policy.validate_uri(raw_uri)?;
        let device_id = canonical_device_id(device_id);
        if let Some(active) = self.active_session_for_device(&device_id).cloned() {
            if !active.is_vulpine_owned() && !allow_foreign_override {
                return Err(MediaControlError::ForeignSessionActive {
                    device_id,
                    session_id: active.session_id,
                    owner: active.session_owner,
                });
            }
            if let Some(existing) = self.sessions.get_mut(&active.session_id) {
                existing.state = FeedState::Stopped;
                existing.updated_at_ms = now_ms;
            }
        }
        let session_id = format!("feed-{}", self.next_seq);
        self.next_seq += 1;
        let session = OwnedFeedSession {
            session_id: session_id.clone(),
            device_id,
            feed_uri: approved_uri,
            session_owner: VULPINE_SESSION_OWNER.to_string(),
            state: FeedState::CastPending,
            started_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        self.sessions.insert(session_id, session.clone());
        Ok(session)
    }

    pub fn mark_playing(
        &mut self,
        session_id: &str,
        now_ms: u64,
    ) -> Result<OwnedFeedSession, MediaControlError> {
        let session = self.sessions.get_mut(session_id).ok_or_else(|| {
            MediaControlError::SessionNotFound {
                session_id: session_id.to_string(),
            }
        })?;
        if !session.is_vulpine_owned() {
            return Err(MediaControlError::ForeignSessionOwnership {
                session_id: session.session_id.clone(),
                owner: session.session_owner.clone(),
            });
        }
        if session.state != FeedState::CastPending {
            return Err(MediaControlError::InvalidFeedTransition {
                session_id: session.session_id.clone(),
                from: session.state,
                to: FeedState::Playing,
            });
        }
        session.state = FeedState::Playing;
        session.updated_at_ms = now_ms;
        Ok(session.clone())
    }

    pub fn stop_feed(
        &mut self,
        device_id: &str,
        session_id: &str,
        allow_foreign_override: bool,
        now_ms: u64,
    ) -> Result<OwnedFeedSession, MediaControlError> {
        let expected_device = canonical_device_id(device_id);
        let session = self.sessions.get_mut(session_id).ok_or_else(|| {
            MediaControlError::SessionNotFound {
                session_id: session_id.to_string(),
            }
        })?;
        if session.device_id != expected_device {
            return Err(MediaControlError::SessionDeviceMismatch {
                session_id: session.session_id.clone(),
                expected_device,
                actual_device: session.device_id.clone(),
            });
        }
        if !session.is_vulpine_owned() && !allow_foreign_override {
            return Err(MediaControlError::ForeignSessionOwnership {
                session_id: session.session_id.clone(),
                owner: session.session_owner.clone(),
            });
        }
        if !session.state.is_active() {
            return Err(MediaControlError::InvalidFeedTransition {
                session_id: session.session_id.clone(),
                from: session.state,
                to: FeedState::Stopped,
            });
        }
        session.state = FeedState::Stopped;
        session.updated_at_ms = now_ms;
        Ok(session.clone())
    }
}
