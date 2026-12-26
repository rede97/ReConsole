use crate::invalid;
#[cfg(target_os = "linux")]
use crate::platform::account;
use reconsole_protocol::{device, valid_name};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
#[cfg(windows)]
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(120);
const ATTEMPTS: u8 = 5;

pub fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "device access denied")
}

pub fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes)
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Role {
    Observe,
    Control,
    Manage,
}

#[derive(Serialize, Deserialize)]
struct Device {
    name: String,
    key: [u8; 32],
    role: Role,
    session: Option<String>,
}

pub struct Grant {
    device: Device,
    revoked: AtomicBool,
}

impl Grant {
    pub fn revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    pub fn authorize(&self, req: &Value) -> io::Result<()> {
        let op = req["op"].as_str().ok_or_else(denied)?;
        let name = req["name"].as_str().filter(|name| valid_name(name));
        if let Some(scope) = &self.device.session
            && !name.is_some_and(|name| name.eq_ignore_ascii_case(scope))
        {
            return Err(denied());
        }
        let unnamed = req.get("name").is_none();
        let unscoped_manage = self.device.session.is_none() && self.device.role == Role::Manage;
        let ok = match op {
            "list" => self.device.session.is_none(),
            "fs.roots" | "fs.home" | "fs.list" | "fs.stat" => unscoped_manage,
            "recent.list" | "recent.remove" | "recent.clear" | "recent.start" | "recent.run"
            | "profile.list" | "profile.create" | "profile.update" | "profile.remove"
            | "profile.start" | "profile.run" => unscoped_manage && unnamed,
            "start" | "run" if unnamed => unscoped_manage,
            "watch" => unnamed || name.is_some(),
            "info" | "snapshot" | "observe" => name.is_some(),
            "attach" | "attach_for" | "detach" | "resize" => {
                name.is_some() && self.device.role != Role::Observe
            }
            "start" | "run" | "restart" | "open" | "kill" | "kill_for" | "forget" => {
                name.is_some() && self.device.role == Role::Manage
            }
            _ => false,
        };
        if ok && !self.revoked() {
            Ok(())
        } else {
            Err(denied())
        }
    }
}

struct Invite {
    expires: Instant,
    role: Role,
    session: Option<String>,
    attempts: u8,
    state: Stage,
}

enum Stage {
    Offered {
        code: String,
        qr: String,
    },
    Pending {
        device: Device,
        confirmation: String,
    },
}

/// Serialized by Service. An invitation can transition to Pending exactly once.
pub struct Devices {
    directory: PathBuf,
    invite: Option<Invite>,
    grants: BTreeMap<String, Arc<Grant>>,
}

impl Devices {
    /// `account_root` is the user's `.reconsole/services/<normalized service>`.
    /// Require re-pairing after upgrade: a per-logon copy cannot tell us whether
    /// another logon has since revoked that device.
    pub fn load(account_root: &Path) -> io::Result<Self> {
        let directory = account_root.join("devices");
        #[cfg(windows)]
        fs::create_dir_all(&directory)?;
        #[cfg(target_os = "linux")]
        account::private_dir(&directory)?;
        let mut store = Self {
            directory,
            grants: BTreeMap::new(),
            invite: None,
        };
        for entry in fs::read_dir(&store.directory)? {
            let path = entry?.path();
            if path.extension().is_some_and(|s| s == "json") {
                #[cfg(windows)]
                let file = File::open(&path)?;
                #[cfg(target_os = "linux")]
                let file = account::open_private(&path)?;
                let device: Device = serde_json::from_reader(file)?;
                if !valid_name(&device.name)
                    || store.path(&device.name) != path
                    || store.known(&device.key)
                {
                    return Err(invalid("invalid device registration"));
                }
                store.insert(device);
            }
        }
        Ok(store)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.join(format!("device-{name}.json"))
    }
    fn known(&self, key: &[u8; 32]) -> bool {
        self.grants.values().any(|g| &g.device.key == key)
    }
    fn insert(&mut self, device: Device) {
        self.grants.insert(
            device.name.clone(),
            Arc::new(Grant {
                device,
                revoked: AtomicBool::new(false),
            }),
        );
    }

    pub fn grant(&self, key: &[u8; 32]) -> io::Result<Arc<Grant>> {
        self.grants
            .values()
            .find(|g| &g.device.key == key)
            .cloned()
            .ok_or_else(denied)
    }

    fn expire(&mut self) {
        if self
            .invite
            .as_ref()
            .is_some_and(|i| Instant::now() >= i.expires || i.attempts == 0)
        {
            self.invite = None;
        }
    }

    pub fn submit(&mut self, key: [u8; 32], req: &Value, packet: &[u8]) -> io::Result<Value> {
        self.expire();
        let name = req["name"]
            .as_str()
            .filter(|s| valid_name(s))
            .ok_or_else(denied)?
            .to_ascii_lowercase();
        if self.grants.contains_key(&name) || self.known(&key) {
            return Err(denied());
        }
        let invite = self.invite.as_mut().ok_or_else(denied)?;
        let Stage::Offered { code, qr } = &invite.state else {
            return Err(denied());
        };
        let supplied = req["invite"].as_str().ok_or_else(denied)?;
        if supplied != code && supplied != qr {
            invite.attempts -= 1;
            return Err(denied());
        }
        let device = Device {
            name,
            key,
            role: invite.role,
            session: invite.session.clone(),
        };
        let reply = json!({
            "pending":device.name, "role":device.role, "session":device.session,
            "fingerprint":device::fingerprint(&device.key),
        });
        invite.state = Stage::Pending {
            device,
            confirmation: device::confirmation(packet),
        };
        Ok(reply)
    }

    pub fn local(&mut self, service: &str, req: &Value) -> io::Result<Value> {
        self.expire();
        match req["op"].as_str() {
            Some("pair") => {
                let role: Role = serde_json::from_value(req["role"].clone())?;
                let session = match &req["session"] {
                    Value::Null => None,
                    Value::String(s) if valid_name(s) => Some(s.to_ascii_lowercase()),
                    _ => return Err(invalid("invalid session scope")),
                };
                let code = format!("{:08}", u64::from_le_bytes(random()?) % 100_000_000);
                let qr = format!(
                    "reconsole:pair:v1:{service}:{:032x}",
                    u128::from_le_bytes(random()?)
                );
                let reply = json!({"code":code, "qr":qr, "role":role, "session":session, "expires_in":TTL.as_secs()});
                self.invite = Some(Invite {
                    expires: Instant::now() + TTL,
                    role,
                    session,
                    attempts: ATTEMPTS,
                    state: Stage::Offered { code, qr },
                });
                Ok(reply)
            }
            Some("pair.cancel") => {
                self.invite = None;
                Ok(Value::Bool(true))
            }
            Some("devices") => {
                let describe = |d: &Device| {
                    json!({
                        "name":d.name, "role":d.role, "session":d.session,
                        "fingerprint":device::fingerprint(&d.key),
                    })
                };
                let pending = match self.invite.as_ref().map(|i| &i.state) {
                    Some(Stage::Pending { device, .. }) => describe(device),
                    _ => Value::Null,
                };
                Ok(
                    json!({"pending":pending,"devices":self.grants.values().map(|g| describe(&g.device)).collect::<Vec<_>>()}),
                )
            }
            Some("devices.approve") => {
                let invite = self.invite.as_ref().ok_or_else(denied)?;
                let Stage::Pending {
                    device,
                    confirmation,
                } = &invite.state
                else {
                    return Err(denied());
                };
                if req["name"] != device.name || req["confirmation"] != *confirmation {
                    return Err(denied());
                }
                let path = self.path(&device.name);
                let tmp =
                    path.with_extension(format!("{:032x}.pending", u128::from_le_bytes(random()?)));
                let bytes = serde_json::to_vec(device)?;
                #[cfg(windows)]
                let mut file = File::create_new(&tmp)?;
                #[cfg(target_os = "linux")]
                let mut file = account::create_private(&tmp)?;
                let saved = file.write_all(&bytes).and_then(|_| file.sync_all());
                drop(file);
                if let Err(error) = saved.and_then(|_| fs::rename(&tmp, path)) {
                    let _ = fs::remove_file(tmp);
                    return Err(error);
                }
                let Stage::Pending { device, .. } = self.invite.take().unwrap().state else {
                    unreachable!()
                };
                self.insert(device);
                Ok(Value::Bool(true))
            }
            Some("devices.revoke") => {
                let name = req["name"].as_str().ok_or_else(denied)?;
                let grant = self
                    .grants
                    .get(name)
                    .ok_or_else(|| invalid("unknown device"))?;
                fs::remove_file(self.path(name))?;
                grant.revoked.store(true, Ordering::Release);
                self.grants.remove(name);
                Ok(Value::Bool(true))
            }
            _ => Err(invalid("invalid device operation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_observer_can_only_watch_its_own_name() {
        let grant = Grant {
            device: Device {
                name: "phone".into(),
                key: [1; 32],
                role: Role::Observe,
                session: Some("work".into()),
            },
            revoked: AtomicBool::new(false),
        };
        let watch = json!({"op":"watch","name":"WORK"});
        grant.authorize(&watch).unwrap();
        for denied in [
            json!({"op":"watch"}),
            json!({"op":"watch","name":null}),
            json!({"op":"watch","name":"other"}),
            json!({"op":"attach","name":"work"}),
        ] {
            assert!(grant.authorize(&denied).is_err());
        }
        grant.revoked.store(true, Ordering::Release);
        assert!(grant.authorize(&watch).is_err());
    }

    #[test]
    fn screen_access_is_read_only_scoped_and_revocable() {
        let mut grant = Grant {
            device: Device {
                name: "tablet".into(),
                key: [1; 32],
                role: Role::Observe,
                session: None,
            },
            revoked: AtomicBool::new(false),
        };
        let observe = json!({"op":"observe","name":"WORK","pid":123});
        let other = json!({"op":"observe","name":"other","pid":123});
        for role in [Role::Observe, Role::Control, Role::Manage] {
            grant.device.role = role;
            grant.device.session = None;
            grant.authorize(&observe).unwrap();
            grant.authorize(&other).unwrap();
            assert!(grant.authorize(&json!({"op":"observe","pid":123})).is_err());
            grant.device.session = Some("work".into());
            grant.authorize(&observe).unwrap();
            assert_eq!(
                grant.authorize(&other).unwrap_err().to_string(),
                denied().to_string()
            );
            let attach = json!({"op":"attach_for","name":"work","pid":123});
            assert_eq!(grant.authorize(&attach).is_ok(), role != Role::Observe);
            let wrong = json!({"op":"attach_for","name":"other","pid":123});
            assert!(grant.authorize(&wrong).is_err());
        }
        grant.revoked.store(true, Ordering::Release);
        assert!(grant.authorize(&observe).is_err());
    }

    #[test]
    fn only_unscoped_managers_can_omit_the_name_on_new_launches() {
        let mut grant = Grant {
            device: Device {
                name: "phone".into(),
                key: [1; 32],
                role: Role::Control,
                session: Some("work".into()),
            },
            revoked: AtomicBool::new(false),
        };
        grant
            .authorize(&json!({"op":"attach","name":"WORK"}))
            .unwrap();
        for op in ["start", "run", "restart", "open", "kill_for"] {
            let req = json!({"op":op,"name":"WORK","cols":80,"rows":24});
            for role in [Role::Observe, Role::Control, Role::Manage] {
                grant.device.role = role;
                assert_eq!(grant.authorize(&req).is_ok(), role == Role::Manage);
            }
            assert!(grant.authorize(&json!({"op":op,"name":"other"})).is_err());
            let unnamed = json!({"op":op});
            assert!(grant.authorize(&unnamed).is_err());
            grant.device.session = None;
            grant.authorize(&req).unwrap();
            for role in [Role::Observe, Role::Control, Role::Manage] {
                grant.device.role = role;
                assert_eq!(
                    grant.authorize(&unnamed).is_ok(),
                    role == Role::Manage && matches!(op, "start" | "run")
                );
            }
            for name in [Value::Null, json!(""), json!("../work"), json!(false)] {
                assert!(grant.authorize(&json!({"op":op,"name":name})).is_err());
            }
            grant.device.session = Some("work".into());
        }
        grant.revoked.store(true, Ordering::Release);
        let open = json!({"op":"open","name":"work"});
        assert!(grant.authorize(&open).is_err());
    }

    #[test]
    fn account_catalogs_are_private_even_with_a_matching_session_name() {
        let mut grant = Grant {
            device: Device {
                name: "phone".into(),
                key: [1; 32],
                role: Role::Manage,
                session: None,
            },
            revoked: AtomicBool::new(false),
        };
        for op in [
            "recent.list",
            "recent.remove",
            "recent.clear",
            "recent.start",
            "recent.run",
            "profile.list",
            "profile.create",
            "profile.update",
            "profile.remove",
            "profile.start",
            "profile.run",
        ] {
            let req = json!({"op":op,"id":"work"});
            let spoof = json!({"op":op,"id":"work","name":"WORK"});
            for role in [Role::Observe, Role::Control, Role::Manage] {
                grant.device.role = role;
                grant.device.session = None;
                assert_eq!(grant.authorize(&req).is_ok(), role == Role::Manage);
                assert!(grant.authorize(&spoof).is_err());
                grant.device.session = Some("work".into());
                assert!(grant.authorize(&req).is_err());
                assert!(grant.authorize(&spoof).is_err());
            }
        }
        grant.device.session = None;
        grant.revoked.store(true, Ordering::Release);
        assert!(grant.authorize(&json!({"op":"recent.list"})).is_err());
        assert!(grant.authorize(&json!({"op":"profile.list"})).is_err());
    }

    #[test]
    fn browsing_requires_an_unscoped_manager_even_with_a_matching_name() {
        let mut grant = Grant {
            device: Device {
                name: "phone".into(),
                key: [1; 32],
                role: Role::Manage,
                session: None,
            },
            revoked: AtomicBool::new(false),
        };
        for op in ["fs.roots", "fs.home", "fs.list", "fs.stat"] {
            for req in [json!({"op":op}), json!({"op":op, "name":"WORK"})] {
                for role in [Role::Observe, Role::Control, Role::Manage] {
                    grant.device.role = role;
                    grant.device.session = None;
                    assert_eq!(grant.authorize(&req).is_ok(), role == Role::Manage);
                    grant.device.session = Some("work".into());
                    assert!(grant.authorize(&req).is_err());
                }
            }
        }
        grant.device.session = None;
        assert!(grant.authorize(&json!({"op":"fs.read"})).is_err());
        grant.revoked.store(true, Ordering::Release);
        assert!(grant.authorize(&json!({"op":"fs.home"})).is_err());
    }

    #[test]
    fn pairing_and_revocation_survive_service_restarts() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "reconsole-devices-{:032x}",
            u128::from_le_bytes(random()?)
        ));
        fs::create_dir(&root)?;
        let services = root.join(".reconsole").join("services");
        let account = services.join("work");
        fs::create_dir_all(&account)?;
        fs::create_dir(services.join("other"))?;
        let mut devices = Devices::load(&account)?;
        assert!(
            devices
                .local(
                    "work",
                    &json!({"op":"pair","role":"manage","session":false})
                )
                .is_err()
        );
        let offer = devices.local(
            "work",
            &json!({"op":"pair","role":"observe","session":"editor"}),
        )?;
        let req = json!({"op":"pair.submit","name":"Phone","invite":offer["code"]});
        let challenge = [3; 32];
        let packet = device::sign(&[7; 32], "work", &challenge, &serde_json::to_vec(&req)?);
        let (key, _) = device::verify("work", &challenge, &packet)?;
        let reply = devices.submit(key, &req, &packet)?;
        let fingerprint = device::fingerprint(&key);
        assert_eq!(reply["fingerprint"], fingerprint);
        let list = json!({"op":"devices"});
        let pending = devices.local("work", &list)?;
        assert_eq!(pending["pending"]["fingerprint"], fingerprint);
        assert!(devices.grant(&key).is_err());
        assert!(Devices::load(&account)?.local("work", &list)?["pending"].is_null());

        let mut approve = json!({"op":"devices.approve","name":"phone","confirmation":"wrong"});
        assert!(devices.local("work", &approve).is_err());
        approve["confirmation"] = device::confirmation(&packet).into();
        devices.local("work", &approve)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let path = devices.path("phone");
            assert_eq!(devices.directory.metadata()?.mode() & 0o777, 0o700);
            assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
            assert!(Devices::load(&account).is_err());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        drop(devices);

        let mut devices = Devices::load(&account)?;
        let approved = devices.local("work", &list)?;
        assert_eq!(approved["devices"][0], pending["pending"]);
        assert!(approved["pending"].is_null());
        assert!(Devices::load(&services.join("other"))?.grant(&key).is_err());
        let grant = devices.grant(&key)?;
        let watch = json!({"op":"watch","name":"editor"});
        grant.authorize(&watch)?;
        assert!(grant.authorize(&json!({"op":"list"})).is_err());
        devices.local("work", &json!({"op":"devices.revoke","name":"phone"}))?;
        assert!(grant.revoked());
        assert!(grant.authorize(&watch).is_err());
        drop(devices);
        assert!(Devices::load(&account)?.grant(&key).is_err());
        fs::remove_dir_all(root)
    }

    #[test]
    fn expiration_and_attempt_limit_apply_to_both_invitation_formats() {
        let mut devices = Devices {
            directory: PathBuf::new(),
            invite: None,
            grants: BTreeMap::new(),
        };
        let offer = json!({"op":"pair","role":"observe"});
        let first = devices.local("work", &offer).unwrap();
        let request = |code: &Value| json!({"name":"phone","invite":code});
        for _ in 0..ATTEMPTS {
            assert!(
                devices
                    .submit([1; 32], &request(&json!("incorrect")), b"")
                    .is_err()
            );
        }
        assert!(
            devices
                .submit([1; 32], &request(&first["qr"]), b"")
                .is_err()
        );
        let second = devices.local("work", &offer).unwrap();
        devices.invite.as_mut().unwrap().expires = Instant::now();
        assert!(
            devices
                .submit([1; 32], &request(&second["code"]), b"")
                .is_err()
        );
        let third = devices.local("work", &offer).unwrap();
        devices
            .submit([1; 32], &request(&third["qr"]), b"proof")
            .unwrap();
        assert!(
            devices
                .submit([2; 32], &request(&third["code"]), b"proof")
                .is_err()
        );
        devices.invite.as_mut().unwrap().expires = Instant::now();
        let approval = json!({"op":"devices.approve","name":"phone","confirmation":device::confirmation(b"proof")});
        assert!(devices.local("work", &approval).is_err());
        assert!(devices.grant(&[1; 32]).is_err());
    }
}
