//! Paging uses a separate SSH channel, but only for a live, negotiated view.
//! Never reattach, look up a replacement by name, or keep a seat for a cache.
use super::{dispatch::Reply, ipc, relay, write_frame};
use crate::invalid;
use reconsole::{HistoryLine, Runtime, View};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(super) struct Views(Mutex<BTreeMap<String, Active>>);

struct Active {
    pid: u32,
    view: Arc<View>,
}

#[derive(Deserialize)]
struct Request<'a> {
    name: &'a str,
    pid: u32,
    session_id: &'a str,
    generation: u64,
    before: u64,
    rows: usize,
}

#[derive(Serialize)]
struct Page<'a> {
    session_id: &'a str,
    sequence: u64,
    generation: u64,
    oldest_line_id: u64,
    next_line_id: u64,
    lines: &'a [HistoryLine],
}

impl Views {
    pub(super) fn serve(
        &self,
        stream: &mut ipc::Stream,
        name: String,
        pid: u32,
        view: View,
    ) -> io::Result<()> {
        let caps = view.capabilities();
        let mut reply = json!({});
        if caps.activity() {
            reply["activity"] = 1.into();
        }
        let Some(id) = caps.session_id() else {
            if !caps.activity() {
                reply = Value::Bool(true);
            }
            write_frame(&mut *stream, &serde_json::to_vec(&json!({"ok":reply}))?)?;
            return relay(stream, &view);
        };
        reply["scrollback"] = json!({"version":1, "session_id":id});
        let ack = serde_json::to_vec(&json!({"ok":reply}))?;
        let view = Arc::new(view);
        self.0.lock().unwrap().insert(
            name.clone(),
            Active {
                pid,
                view: view.clone(),
            },
        );
        let result = write_frame(&mut *stream, &ack).and_then(|()| relay(stream, &view));
        // A rapid detach and reattach can replace this entry before the old
        // relay sees EOF. Its cleanup must not unregister the new reader.
        let mut active = self.0.lock().unwrap();
        if active
            .get(&name)
            .is_some_and(|a| Arc::ptr_eq(&a.view, &view))
        {
            active.remove(&name);
        }
        result
    }

    pub(super) fn page(&self, req: &Value) -> io::Result<Reply> {
        let r = Request::deserialize(req).map_err(|_| invalid("invalid history page request"))?;
        if !reconsole::valid_name(r.name) || r.pid == 0 || !(1..=128).contains(&r.rows) {
            return Err(invalid("invalid history page selector"));
        }
        let view = self
            .0
            .lock()
            .unwrap()
            .get(&r.name.to_ascii_lowercase())
            .filter(|a| a.pid == r.pid && a.view.capabilities().session_id() == Some(r.session_id))
            .map(|a| a.view.clone())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "history view is no longer active",
                )
            })?;
        // Do not serialize live terminal traffic behind a host export or SSH write.
        let page = view.history_page(r.generation, r.before, r.rows)?;
        drop(view);
        Reply::data(Page {
            session_id: r.session_id,
            sequence: page.boundary.sequence,
            generation: page.boundary.generation,
            oldest_line_id: page.boundary.first,
            next_line_id: page.boundary.next,
            lines: &page.lines,
        })
    }
}

pub(super) fn configure(runtime: &Runtime, req: &Value) -> io::Result<Reply> {
    let count = |v: &Value| u32::deserialize(v).map_err(|_| invalid("expected history rows"));
    let rows = count(&req["rows"])?;
    let expected = req.get("expected").map(count).transpose()?;
    runtime.set_history_rows(rows, expected)?;
    Reply::data(json!({"rows":rows}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_rejects_invalid_selectors_before_lookup() {
        let views = Views::default();
        let req = json!({"name":"shell", "pid":5, "session_id":"a".repeat(32), "generation":0, "before":3, "rows":128});
        assert_eq!(
            views.page(&req).err().unwrap().kind(),
            io::ErrorKind::NotConnected
        );
        for (key, value) in [
            ("rows", json!(129)),
            ("rows", json!(0)),
            ("pid", json!(0)),
            ("pid", json!(4294967297_u64)),
            ("name", json!("../test")),
            ("before", json!(-1)),
        ] {
            let mut bad = req.clone();
            bad[key] = value;
            assert_eq!(
                views.page(&bad).err().unwrap().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
