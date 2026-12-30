//! ReConsole SSH protocol negotiation. A channel carries a hello exchange
//! followed by a single operation. Neither the software release number nor
//! the native terminal protocol determines service compatibility.
use crate::{ssh_client, valid_name};
use serde_json::{Value, json};
use std::{fmt, io};

/// Bound both handshake frames before allocating their bodies.
pub const MAX_HELLO: usize = 4096;
/// Major versions must match. The lower minor is the shared revision.
pub const CURRENT: Version = Version { major: 2, minor: 0 };

/// SSH wire protocol revision, independent of the software release number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    /// Incompatible revisions have different major numbers.
    pub major: u16,
    /// Peers use the lower of their two minor numbers.
    pub minor: u16,
}

impl Version {
    fn parse(v: &Value) -> Result<Self, Error> {
        let number = |n: &Value| {
            n.as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .ok_or(Error::Invalid)
        };
        let major = number(&v["major"])?;
        if major == 0 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            major,
            minor: number(&v["minor"])?,
        })
    }

    fn json(self) -> Value {
        json!({"major": self.major, "minor": self.minor})
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}.{}", self.major, self.minor)
    }
}

/// Optional operations. New feature names are ignored by older peers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Features {
    /// Permit paged terminal views and history operations.
    pub scrollback: bool,
    /// Permit read-only snapshots and screen subscriptions on Windows.
    pub observe: bool,
    /// Permit listing, replaying and removing recent launches.
    pub recent: bool,
    /// Permit installing a public key for the authenticated SSH account.
    pub install_key: bool,
    /// Permit a separate `status.watch` host telemetry subscription.
    pub status: bool,
    /// SSH `attach_for` may explicitly request a Zstd download.
    pub zstd: bool,
    /// Eligible SSH operations may opt in to individually compressed responses.
    pub zstd_frames: bool,
}

impl Features {
    const ALL: Self = Self {
        scrollback: true,
        observe: true,
        recent: true,
        install_key: true,
        status: true,
        zstd: true,
        zstd_frames: true,
    };

    fn parse(v: &Value) -> Result<Self, Error> {
        let names = v
            .as_array()
            .filter(|a| a.len() <= 64)
            .ok_or(Error::Invalid)?;
        let mut features = Self::default();
        for (i, value) in names.iter().enumerate() {
            let name = value
                .as_str()
                .filter(|s| valid_name(s))
                .ok_or(Error::Invalid)?;
            if names[..i].contains(value) {
                return Err(Error::Invalid);
            }
            match name {
                "scrollback" => features.scrollback = true,
                "observe" => features.observe = true,
                "recent" => features.recent = true,
                "install_key" => features.install_key = true,
                "status" => features.status = true,
                "zstd" => features.zstd = true,
                "zstd_frames" => features.zstd_frames = true,
                _ => {}
            }
        }
        Ok(features)
    }

    fn json(self) -> Value {
        let flags = [
            ("scrollback", self.scrollback),
            ("observe", self.observe),
            ("recent", self.recent),
            ("install_key", self.install_key),
            ("status", self.status),
            ("zstd", self.zstd),
            ("zstd_frames", self.zstd_frames),
        ];
        Value::Array(
            flags
                .into_iter()
                .filter_map(|(name, on)| on.then(|| Value::from(name)))
                .collect(),
        )
    }

    /// A bridge cannot grant features that the client did not offer.
    pub fn is_subset_of(self, other: Self) -> bool {
        (!self.scrollback || other.scrollback)
            && (!self.observe || other.observe)
            && (!self.recent || other.recent)
            && (!self.install_key || other.install_key)
            && (!self.status || other.status)
            && (!self.zstd || other.zstd)
            && (!self.zstd_frames || other.zstd_frames)
    }

    /// Tests only the feature requirement. This is not authorization or
    /// argument validation; local-owner operations still require local IPC.
    pub fn allows(&self, request: &Value) -> bool {
        self.missing(request).is_none()
    }

    /// The name of the unnegotiated capability needed for an operation.
    pub fn missing(&self, request: &Value) -> Option<&'static str> {
        match request["op"].as_str()? {
            "attach_for" if request.get("view").is_some() && !self.scrollback => Some("scrollback"),
            "attach_for" if request.get("compression").is_some() && !self.zstd => Some("zstd"),
            "history.get" | "history.set" | "history.page" if !self.scrollback => {
                Some("scrollback")
            }
            "observe" | "snapshot" if !self.observe => Some("observe"),
            "ssh.install_key" if !self.install_key => Some("install_key"),
            "status.watch" if !self.status => Some("status"),
            op if op.starts_with("recent.") && !self.recent => Some("recent"),
            _ if request.get("accept_zstd").is_some() && !self.zstd_frames => Some("zstd_frames"),
            _ => None,
        }
    }
}

/// Build the first frame, without embedding an operation or any arguments.
pub fn request(client: Value) -> io::Result<Value> {
    let mut hello =
        json!({"op":"hello", "protocol":CURRENT.json(), "capabilities":Features::ALL.json()});
    hello["client"] = client;
    ssh_client(&hello)?;
    Ok(hello)
}

/// Client proposal parsed from a single channel's opening `hello` frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    /// Highest protocol revision the client supports.
    pub protocol: Version,
    /// Features offered by the client, before platform and manager selection.
    pub capabilities: Features,
}

/// Validate the client's opening frame before starting the manager. A
/// different major is reported separately so the client can show both ends.
pub fn offer(frame: &Value) -> io::Result<Offer> {
    if frame["op"] != "hello"
        || frame.get("compression").is_some()
        || frame.get("accept_zstd").is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "protocol handshake required",
        ));
    }
    ssh_client(frame)?;
    let invalid = |_| io::Error::new(io::ErrorKind::InvalidData, "invalid protocol handshake");
    Ok(Offer {
        protocol: Version::parse(&frame["protocol"]).map_err(invalid)?,
        capabilities: Features::parse(&frame["capabilities"]).map_err(invalid)?,
    })
}

/// A bounded rejection with a machine-readable version, never user input.
pub fn rejection(code: &str) -> Value {
    let error = if code == "protocol_mismatch" {
        "incompatible protocol"
    } else {
        "protocol handshake required"
    };
    json!({"error":error,"code":code,"protocol":CURRENT.json()})
}

impl Offer {
    /// The features offered by both parties on this platform.
    pub fn selected(self, platform: &str) -> Features {
        Features {
            observe: self.capabilities.observe && platform == "windows",
            ..self.capabilities
        }
    }

    /// The manager reports its own maximum version, not the client's.
    pub fn reply(self, software: &str, platform: &str) -> Value {
        if self.protocol.major != CURRENT.major {
            return rejection("protocol_mismatch");
        }
        json!({"ok": {"protocol":CURRENT.json(),"version":software,"platform":platform,
            "capabilities":self.selected(platform).json()}})
    }
}

/// Information verified for one SSH channel. Never cache across reconnects.
#[derive(Debug, PartialEq, Eq)]
pub struct Negotiated {
    /// Common protocol revision for the next operation.
    pub protocol: Version,
    /// Highest protocol revision reported by the manager.
    pub remote: Version,
    /// Manager software version, for display rather than feature detection.
    pub version: String,
    /// Operating system reported by the manager, such as `linux` or `windows`.
    pub platform: String,
    /// Optional operations and encodings available on this channel.
    pub capabilities: Features,
}

/// Reason the client cannot send an operation after the hello exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The peer did not provide a protocol handshake.
    Legacy,
    /// The reply was malformed or internally inconsistent.
    Invalid,
    /// The bridge could not reach or start the manager.
    ManagerUnavailable,
    /// The peer advertised a different protocol major version.
    Incompatible(Version),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Legacy => write!(
                f,
                "ReConsole {CURRENT} handshake required; upgrade the remote bridge and manager"
            ),
            Self::Invalid => {
                f.write_str("Invalid ReConsole handshake; check the remote service version")
            }
            Self::ManagerUnavailable => f.write_str("SSH connected but the ReConsole manager is unavailable; check service status, permissions and the installed bridge"),
            Self::Incompatible(v) => write!(
                f,
                "Incompatible ReConsole protocol: client {CURRENT}, service {v}. Upgrade the {}.",
                if v.major < CURRENT.major {
                    "remote service"
                } else {
                    "client"
                }
            ),
        }
    }
}
impl std::error::Error for Error {}

pub(crate) fn valid_version(version: &str) -> bool {
    (1..=64).contains(&version.len())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// Parse the entire response envelope before sending anything else. In
/// particular, the legacy `ok:true` ACK is not a successful handshake.
pub fn negotiate(reply: &Value) -> Result<Negotiated, Error> {
    if reply.get("accept_zstd").is_some() || reply["ok"].get("accept_zstd").is_some() {
        return Err(Error::Invalid);
    }
    if reply.get("error").is_some() {
        if reply.get("ok").is_some() || !reply["error"].is_string() {
            return Err(Error::Invalid);
        }
        if reply["code"] == "manager_unavailable" {
            return Err(Error::ManagerUnavailable);
        }
        if matches!(
            reply["code"].as_str(),
            Some("protocol_mismatch" | "protocol_required")
        ) {
            let remote = Version::parse(&reply["protocol"])?;
            if remote.major != CURRENT.major {
                return Err(Error::Incompatible(remote));
            }
            return Err(Error::Invalid);
        }
        return Err(Error::Legacy);
    }
    if reply.get("protocol").is_some() || reply.get("code").is_some() {
        return Err(Error::Invalid);
    }
    let ok = &reply["ok"];
    if ok == true || ok.is_object() && ok.get("protocol").is_none() {
        return Err(Error::Legacy);
    }
    let remote = Version::parse(&ok["protocol"])?;
    if remote.major != CURRENT.major {
        return Err(Error::Incompatible(remote));
    }
    let version = ok["version"]
        .as_str()
        .filter(|s| valid_version(s))
        .ok_or(Error::Invalid)?;
    let platform = ok["platform"]
        .as_str()
        .filter(|s| valid_name(s))
        .ok_or(Error::Invalid)?;
    Ok(Negotiated {
        protocol: Version {
            major: CURRENT.major,
            minor: remote.minor.min(CURRENT.minor),
        },
        remote,
        version: version.into(),
        platform: platform.into(),
        capabilities: Features::parse(&ok["capabilities"])?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> Value {
        request(json!({"name":"office","platform":"android","app":"terraterm"})).unwrap()
    }

    #[test]
    fn major_mismatch_blocks_both_rejection_and_unsupported_success() {
        let mut req = client();
        req["protocol"]["major"] = 1.into();
        let denied = offer(&req).unwrap().reply("0.2.0", "linux");
        assert_eq!(denied["code"], "protocol_mismatch");
        assert!(denied.get("ok").is_none());
        for major in [1, 3] {
            let v = Version { major, minor: 7 };
            for reply in [
                json!({"ok":{"protocol":v.json()}}),
                json!({"error":"not safe to echo","code":"protocol_mismatch","protocol":v.json()}),
            ] {
                assert_eq!(negotiate(&reply), Err(Error::Incompatible(v)));
            }
        }
        for old in [
            json!({"ok":true}),
            json!({"error":"missing field"}),
            json!({"error":"unknown operation"}),
        ] {
            assert_eq!(negotiate(&old), Err(Error::Legacy));
        }
    }

    #[test]
    fn independent_release_and_minor_use_only_common_features() {
        let mut req = client();
        req["capabilities"] = json!(["observe", "scrollback", "future"]);
        let proposal = offer(&req).unwrap();
        let mut reply = proposal.reply("4.8.9-rc.1+build", "linux");
        reply["ok"]["protocol"]["minor"] = json!(CURRENT.minor + 1);
        let hello = negotiate(&reply).unwrap();
        assert_eq!(hello.protocol, CURRENT);
        assert_eq!(hello.remote.minor, CURRENT.minor + 1);
        assert_eq!(hello.version, "4.8.9-rc.1+build");
        assert_eq!(
            hello.capabilities,
            Features {
                scrollback: true,
                ..Features::default()
            }
        );
        assert!(proposal.selected("windows").observe);
        assert!(hello.capabilities.is_subset_of(proposal.capabilities));
        assert!(!proposal.capabilities.is_subset_of(hello.capabilities));
        assert!(!hello.capabilities.allows(&json!({"op":"recent.list"})));
        assert!(hello.capabilities.allows(&json!({"op":"history.page"})));
        let none = Features::default();
        for op in [
            "history.set",
            "status.watch",
            "observe",
            "snapshot",
            "recent.run",
            "ssh.install_key",
        ] {
            assert!(!none.allows(&json!({"op":op})));
        }
        assert!(!none.allows(&json!({"op":"attach_for","view":1})));
        for op in ["watch", "start", "attach_for"] {
            assert!(none.allows(&json!({"op":op})));
        }
    }

    #[test]
    fn zstd_is_negotiated_independently_of_the_terminal_view() {
        let mut req = client();
        assert!(offer(&req).unwrap().capabilities.zstd);
        let compressed = json!({"op":"attach_for","compression":"zstd"});
        let view = json!({"op":"attach_for","compression":"zstd","view":1});
        for platform in ["linux", "windows"] {
            for (names, missing) in [
                (json!(["zstd"]), Some("scrollback")),
                (json!(["scrollback"]), Some("zstd")),
                (json!(["scrollback", "zstd"]), None),
            ] {
                req["capabilities"] = names;
                let reply = offer(&req).unwrap().reply("0.2.0", platform);
                let features = negotiate(&reply).unwrap().capabilities;
                assert_eq!(features.missing(&view), missing);
                assert!(features.allows(&json!({"op":"attach_for"})));
                assert_eq!(features.allows(&compressed), missing != Some("zstd"));
                let plain = Features {
                    zstd: false,
                    ..features
                };
                assert_eq!(features.is_subset_of(plain), missing == Some("zstd"));
            }
        }
        req["compression"] = "zstd".into();
        assert!(offer(&req).is_err());
    }

    #[test]
    fn frame_opt_in_never_grants_the_operation_or_terminal_compression() {
        let mut hello = client();
        let modern = offer(&hello).unwrap();
        assert!(modern.capabilities.zstd_frames);
        hello["capabilities"] = json!(["zstd_frames"]);
        let frames = offer(&hello).unwrap();
        for platform in ["linux", "windows"] {
            let selected = negotiate(&frames.reply("1.0", platform))
                .unwrap()
                .capabilities;
            assert!(selected.zstd_frames);
            assert!(!selected.is_subset_of(Features::default()));
            assert_eq!(
                selected.missing(&json!({"op":"attach_for","compression":"zstd"})),
                Some("zstd")
            );
            let all = modern.selected(platform);
            let old = Features {
                zstd_frames: false,
                ..all
            };
            assert!(!all.is_subset_of(old));
            for (op, base) in [
                ("list", None),
                ("watch", None),
                ("observe", Some("observe")),
                ("snapshot", Some("observe")),
                ("history.page", Some("scrollback")),
            ] {
                let request = json!({"op":op,"accept_zstd":true});
                assert_eq!(selected.missing(&request), base);
                if old.allows(&json!({"op":op})) {
                    assert_eq!(old.missing(&request), Some("zstd_frames"));
                    assert!(all.allows(&request));
                }
            }
        }
        hello["accept_zstd"] = true.into();
        assert!(offer(&hello).is_err());
        let mut ack = modern.reply("1.0", "windows");
        ack["ok"]["accept_zstd"] = true.into();
        assert_eq!(negotiate(&ack), Err(Error::Invalid));
    }

    #[test]
    fn status_requires_mutual_opt_in_but_never_changes_session_watch() {
        let mut legacy = client();
        let modern = offer(&legacy).unwrap();
        legacy["capabilities"]
            .as_array_mut()
            .unwrap()
            .retain(|v| v != "status");
        let old = offer(&legacy).unwrap();
        for platform in ["linux", "windows"] {
            let selected = negotiate(&old.reply("0.2.0", platform))
                .unwrap()
                .capabilities;
            assert_eq!(selected.missing(&crate::status::request()), Some("status"));
            assert!(selected.allows(&json!({"op":"watch"})));
            let new = modern.selected(platform);
            assert!(!new.is_subset_of(selected));
            assert!(new.allows(&crate::status::request()));
        }
    }

    #[test]
    fn malformed_negotiation_never_turns_into_legacy_operation_access() {
        let hello = client();
        let valid = offer(&hello).unwrap().reply("0.2.0", "windows");
        for field in ["code", "protocol", "error"] {
            let mut conflicting = valid.clone();
            conflicting[field] = json!("protocol_mismatch");
            assert_eq!(negotiate(&conflicting), Err(Error::Invalid));
        }
        for (key, value) in [
            ("capabilities", json!(["recent", "recent"])),
            ("capabilities", json!(false)),
            ("capabilities", json!(["a\u{1b}b"])),
            ("capabilities", json!([null])),
            ("protocol", json!({"major":2,"minor":-1})),
            ("protocol", json!({"major":65538,"minor":0})),
            ("protocol", json!({"major":2,"minor":"0"})),
            ("protocol", json!({"major":0,"minor":0})),
        ] {
            let mut req = hello.clone();
            req[key] = value.clone();
            assert!(offer(&req).is_err());
            let mut reply = valid.clone();
            reply["ok"][key] = value;
            assert_eq!(negotiate(&reply), Err(Error::Invalid));
        }
        for field in ["platform", "version"] {
            let mut bad = valid.clone();
            bad["ok"][field] = "unsafe\ntext".into();
            assert_eq!(negotiate(&bad), Err(Error::Invalid));
        }
    }
}
