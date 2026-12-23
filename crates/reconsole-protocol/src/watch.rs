//! Metadata-only session subscriptions. No terminal input or screen data.
//!
//! After the service acknowledges a `watch` request, use [`read_event`] on
//! the authenticated stream, or parse each line from `reconsole watch` as
//! JSON. Keep one [`State`] per subscription, discarding it on disconnect.
//!
//! ```
//! use reconsole_protocol::watch::State;
//! use serde_json::json;
//!
//! let mut state = State::default();
//! let sessions = state.apply(json!({
//!     "event": "initial", "sessions": [{"name": "work", "status": "exited"}], "removed": []
//! }))?;
//! assert_eq!(sessions["work"]["status"], "exited");
//! # Ok::<(), std::io::Error>(())
//! ```
use crate::{MAX_REPLY, read_frame, valid_name};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{self, Read};

/// Read the next length-prefixed JSON event, skipping idle heartbeats.
/// An error reply (including revocation) or EOF ends the subscription.
pub fn read_event(reader: &mut impl Read) -> io::Result<Value> {
    loop {
        let frame = read_frame(reader, MAX_REPLY)?;
        if frame.is_empty() {
            continue;
        }
        let event: Value = serde_json::from_slice(&frame)?;
        if let Some(message) = event["error"].as_str() {
            return Err(io::Error::other(message.to_owned()));
        }
        return Ok(event);
    }
}

/// Current session rows keyed by name, independent of any window or renderer.
#[derive(Default)]
pub struct State {
    rows: Option<BTreeMap<String, Value>>,
}

impl State {
    /// Replace the entire state on `initial`, or apply a `change` since the
    /// previous event. Each update replaces a whole row, including any optional
    /// host telemetry. The `name` field becomes the map key. On error discard
    /// this subscription; do not apply further deltas without a new baseline.
    pub fn apply(&mut self, event: Value) -> io::Result<&BTreeMap<String, Value>> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid watch event");
        let previous = self.rows.take();
        let Value::Object(mut event) = event else {
            return Err(invalid());
        };
        let mut rows = match event.get("event").and_then(Value::as_str) {
            Some("initial") => BTreeMap::new(),
            Some("change") => previous.ok_or_else(invalid)?,
            _ => return Err(invalid()),
        };
        let removed = event
            .get("removed")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        for name in removed {
            let name = name
                .as_str()
                .filter(|s| valid_name(s))
                .ok_or_else(invalid)?;
            rows.remove(name);
        }
        let Some(Value::Array(updates)) = event.remove("sessions") else {
            return Err(invalid());
        };
        for mut row in updates {
            let Some(Value::String(name)) = row.as_object_mut().and_then(|o| o.remove("name"))
            else {
                return Err(invalid());
            };
            if !valid_name(&name) || !row["status"].is_string() {
                return Err(invalid());
            }
            rows.insert(name, row);
        }
        Ok(self.rows.insert(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write_frame;
    use serde_json::json;

    #[test]
    fn exit_removal_and_reconnect_discard_stale_host_data() {
        let mut state = State::default();
        let change = json!({"event":"change","sessions":[{"name":"job","status":"exited"}],"removed":["old"]});
        assert!(state.apply(change.clone()).is_err());
        let rows = state.apply(json!({"event":"initial","sessions":[
            {"name":"job","status":"detached","host":{"pid":51,"telemetry":{"activity":{"percent":70}}}},
            {"name":"old","status":"exited"}
        ],"removed":[]})).unwrap();
        assert_eq!(rows["job"]["host"]["telemetry"]["activity"]["percent"], 70);
        let rows = state.apply(change).unwrap();
        assert!(!rows.contains_key("old"));
        assert_eq!(rows["job"], json!({"status":"exited"}));
        assert!(
            state
                .apply(json!({"event":"initial","sessions":[],"removed":[]}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn malformed_names_and_revocation_are_not_updates() {
        let mut state = State::default();
        assert!(state.apply(json!({"event":"initial","sessions":[{"name":"\u{1b}[2J","status":"exited"}],"removed":[]})).is_err());
        let mut stream = Vec::new();
        write_frame(&mut stream, &[]).unwrap();
        write_frame(&mut stream, br#"{"error":"device access revoked"}"#).unwrap();
        assert_eq!(
            read_event(&mut &stream[..]).unwrap_err().to_string(),
            "device access revoked"
        );
    }
}
