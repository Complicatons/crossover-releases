use std::net::IpAddr;

use lan_mouse_ipc::{ClientConfig, ClientHandle, DEFAULT_PORT, Position};

use crate::state::Peer;

pub const EDGES: [Position; 4] = [
    Position::Left,
    Position::Right,
    Position::Top,
    Position::Bottom,
];

pub fn edge_name(position: Position) -> &'static str {
    match position {
        Position::Left => "Left",
        Position::Right => "Right",
        Position::Top => "Top",
        Position::Bottom => "Bottom",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceDraft {
    pub endpoint: String,
    pub port: String,
    pub edge: Position,
    pub active: bool,
    pub fixed_ips: String,
    pub enter: String,
    pub leave: String,
}

impl DeviceDraft {
    pub fn new(edge: Position) -> Self {
        Self {
            endpoint: String::new(),
            port: DEFAULT_PORT.to_string(),
            edge,
            active: true,
            fixed_ips: String::new(),
            enter: String::new(),
            leave: String::new(),
        }
    }

    pub fn from_peer(peer: &Peer) -> Self {
        let config = &peer.config;
        let (endpoint, fixed_ips) = match (&config.hostname, config.fix_ips.split_first()) {
            (Some(host), _) if !host.is_empty() => (host.clone(), config.fix_ips.as_slice()),
            (_, Some((ip, extra))) => (ip.to_string(), extra),
            _ => (String::new(), &[][..]),
        };
        Self {
            endpoint,
            port: config.port.to_string(),
            edge: config.pos,
            active: peer.state.active,
            fixed_ips: fixed_ips
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            enter: config.cmd.clone().unwrap_or_default(),
            leave: config.leave_cmd.clone().unwrap_or_default(),
        }
    }

    pub fn validate(&self) -> Result<ClientConfig, FormError> {
        let endpoint = self.endpoint.trim();
        let primary_ip = endpoint.parse::<IpAddr>().ok();
        let hostname = match (endpoint.is_empty(), primary_ip) {
            (true, _) | (_, Some(_)) => None,
            (_, None) if valid_hostname(endpoint) => Some(endpoint.to_owned()),
            _ => return Err(FormError::Endpoint),
        };
        let port = parse_port(&self.port).ok_or(FormError::Port)?;
        let mut fix_ips = primary_ip.into_iter().collect::<Vec<_>>();
        for address in self
            .fixed_ips
            .split(|ch: char| ch.is_whitespace() || ch == ',')
        {
            if address.is_empty() {
                continue;
            }
            let ip = address
                .parse()
                .map_err(|_| FormError::FixedIp(address.to_owned()))?;
            if !fix_ips.contains(&ip) {
                fix_ips.push(ip);
            }
        }
        if hostname.is_none() && fix_ips.is_empty() {
            return Err(FormError::Endpoint);
        }
        Ok(ClientConfig {
            hostname,
            fix_ips,
            port,
            pos: self.edge,
            cmd: optional_text(&self.enter),
            leave_cmd: optional_text(&self.leave),
        })
    }
}

fn valid_hostname(endpoint: &str) -> bool {
    let hostname = endpoint.strip_suffix('.').unwrap_or(endpoint);
    hostname.len() <= 253
        && hostname.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        })
        && !hostname
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
}

pub fn parse_port(text: &str) -> Option<u16> {
    text.trim().parse().ok().filter(|port| *port != 0)
}

fn optional_text(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[derive(Debug, PartialEq, Eq)]
pub enum FormError {
    Endpoint,
    Port,
    FixedIp(String),
}

impl std::fmt::Display for FormError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Endpoint => f.write_str("Enter a hostname, IPv4 address or IPv6 address."),
            Self::Port => f.write_str("Enter a port between 1 and 65535."),
            Self::FixedIp(address) => write!(f, "Invalid fixed IP address: {address}"),
        }
    }
}

pub struct DeviceEditor {
    pub handle: Option<ClientHandle>,
    pub original: DeviceDraft,
    pub draft: DeviceDraft,
    pub advanced: bool,
    pub show_validation: bool,
    pub focus_address: bool,
    pub confirm_discard: bool,
    pub confirm_remove: bool,
}

impl DeviceEditor {
    pub fn new(handle: Option<ClientHandle>, draft: DeviceDraft) -> Self {
        Self {
            handle,
            original: draft.clone(),
            draft,
            advanced: false,
            show_validation: false,
            focus_address: true,
            confirm_discard: false,
            confirm_remove: false,
        }
    }
}

pub fn matches_config(peer: &Peer, config: &ClientConfig) -> bool {
    let saved = &peer.config;
    saved.hostname == config.hostname
        && saved.port == config.port
        && saved.pos == config.pos
        && saved.cmd == config.cmd
        && saved.leave_cmd == config.leave_cmd
        && saved.fix_ips.len() == config.fix_ips.len()
        && saved.fix_ips.iter().all(|ip| config.fix_ips.contains(ip))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_endpoint_preserves_distinct_fixed_addresses() {
        let mut draft = DeviceDraft::new(Position::Right);
        draft.endpoint = "::1".into();
        draft.fixed_ips = "192.168.0.2, ::1".into();
        let config = draft.validate().unwrap();
        assert_eq!(config.hostname, None);
        assert_eq!(config.fix_ips.len(), 2);
        assert_eq!(config.fix_ips[0].to_string(), "::1");
    }

    #[test]
    fn edit_round_trips_a_device_configured_with_multiple_fixed_ips() {
        let config = ClientConfig {
            fix_ips: vec!["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()],
            ..ClientConfig::default()
        };
        let peer = Peer {
            handle: 0,
            config: config.clone(),
            state: Default::default(),
        };
        assert_eq!(DeviceDraft::from_peer(&peer).validate().unwrap(), config);
    }

    #[test]
    fn rejects_invalid_endpoints_and_ports() {
        let mut draft = DeviceDraft::new(Position::Right);
        draft.endpoint = "192.168.0.999".into();
        assert_eq!(draft.validate(), Err(FormError::Endpoint));
        draft.endpoint = "desk-02.local".into();
        draft.port = "0".into();
        assert_eq!(draft.validate(), Err(FormError::Port));
    }
}
