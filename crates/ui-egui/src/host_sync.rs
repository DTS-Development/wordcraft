//! Simultaneous editing on the host bridge (open option `sync`): the messages between the page
//! and the host, in order, drive the open document's [`wordcraft_collab::WordSync`].
//!
//! From the host (kept in order, handled once the host's document is open): `collab-sync-state`
//! `{ rev, reset, floor }`, `collab-apply` `{ changes: [{ rev, baseRev, own?, data: { v, ops } }], floor? }`,
//! `collab-ids` `{ from, count }`, and an `open` marker the bridge adds for each `wordcraft:open`
//! (`{ type: "open", sync }`). To the host: `collab-changed`, `collab-id-lease`.

use crate::WordApp;
use serde_json::{Value, json};
use std::collections::VecDeque;
use wordcraft_collab::{Entry, WordOp};

/// Ids asked for per lease, and the stock below which another is asked for.
const LEASE: u64 = 4096;
const LEASE_LOW: u64 = 1024;

/// What the host said about the saved revision the document is reopened at.
struct Reset {
    rev: u64,
    floor: Option<u64>,
    /// `meta.ids` of the snapshot: the ids the tables, rows and columns had when it was saved.
    ids: Option<Vec<u64>>,
}

#[derive(Default)]
pub struct HostSync {
    /// Messages from the host not yet handled (the bridge pushes, `pump_sync` pops).
    pub inbox: VecDeque<Value>,
    /// Messages for the host (the bridge posts them after each pass).
    pub outbox: Vec<Value>,
    /// The open document takes part in simultaneous editing.
    on: bool,
    /// `collab-sync-state` has come for this document: its changes may go out.
    ready: bool,
    /// A reset state came while the old document was still open: it waits for the reload.
    reset_pending: Option<Reset>,
    /// An id lease was asked for and not answered yet.
    lease_out: bool,
}

impl WordApp {
    /// Handle the host's sync messages, then queue what goes out. Cheap when sync is not in use.
    pub fn pump_sync(&mut self) {
        while self.host_document_ready() {
            let Some(m) = self.host_sync.inbox.pop_front() else { break };
            self.handle_sync(&m);
        }
        self.flush_sync();
    }

    fn handle_sync(&mut self, m: &Value) {
        let num = |k: &str| m.get(k).and_then(Value::as_u64);
        match m.get("type").and_then(Value::as_str) {
            Some("open") => {
                let hs = &mut self.host_sync;
                hs.ready = false;
                hs.lease_out = false;
                let had = self.session.sync.is_some() || hs.reset_pending.is_some();
                hs.on = m.get("sync").and_then(Value::as_bool) == Some(true) || had;
                if !hs.on {
                    self.session.sync_old = None;
                } else if let Some(r) = hs.reset_pending.take() {
                    self.start_or_reset_sync(r);
                }
            }
            Some("wordcraft:collab-sync-state") if self.host_sync.on => {
                let (Some(rev), floor) = (num("rev"), num("floor")) else { return };
                let ids = m.pointer("/meta/ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).collect::<Vec<_>>());
                let reset = Reset { rev, floor, ids };
                if m.get("reset").and_then(Value::as_bool) == Some(true) {
                    if self.session.sync_old.is_some() {
                        // The reload already replaced the document.
                        self.start_or_reset_sync(reset);
                    } else {
                        self.host_sync.reset_pending = Some(reset);
                    }
                } else {
                    if self.session.sync.is_none() {
                        self.start_or_reset_sync(reset);
                    } else if let (Some(f), Some(sync)) = (floor, self.session.sync.as_mut()) {
                        sync.welcome_floor(f);
                    }
                    self.host_sync.ready = self.session.sync.is_some();
                }
            }
            Some("wordcraft:collab-apply") if self.host_sync.on => self.apply_changes(m),
            Some("wordcraft:collab-reject") if self.host_sync.on => {
                // A refused change will never be confirmed: the pages can't be kept equal from here.
                let reason = m.get("reason").and_then(Value::as_str).unwrap_or("unknown");
                self.sync_failed(&format!("the server refused a change ({reason})"));
            }
            Some("wordcraft:collab-ids") => {
                if let (Some(from), Some(count), Some(sync)) = (num("from"), num("count"), self.session.sync.as_mut()) {
                    sync.ids.add_lease(from, count);
                }
                self.host_sync.lease_out = false;
            }
            _ => {}
        }
    }

    /// The document is the one at saved revision `rev`: start syncing it, or carry the earlier
    /// sync state (unconfirmed edits) over onto it.
    fn start_or_reset_sync(&mut self, r: Reset) {
        let Reset { rev, floor, ids } = r;
        let result = match self.session.sync_old.take() {
            Some(old) => self
                .session
                .sync_reset(old, rev, ids.as_deref())
                .map(|lost| {
                    if lost > 0 {
                        log::warn!("sync reset: {lost} unconfirmed edit(s) could not be kept");
                        self.status(format!("{lost} edit(s) made while offline could not be kept."));
                    }
                })
                .map_err(|e| e.to_string()),
            None => match ids.as_deref() {
                Some(t) => self.session.enable_sync_with_ids(rev, 0, t),
                None => self.session.enable_sync(rev, 0),
            },
        };
        match result {
            Ok(()) => {
                if let (Some(f), Some(sync)) = (floor, self.session.sync.as_mut()) {
                    sync.welcome_floor(f);
                }
                self.host_sync.ready = true;
            }
            Err(e) => self.sync_failed(&e),
        }
    }

    fn apply_changes(&mut self, m: &Value) {
        let Some(changes) = m.get("changes").and_then(Value::as_array) else { return };
        // The others' places move with the edits too (the caret and selection do inside the session).
        self.session.sync_track = self.remote_cursors.iter().flat_map(|c| [c.anchor.clone(), c.head.clone()]).collect();
        self.apply_each(changes);
        let moved = std::mem::take(&mut self.session.sync_track);
        if moved.len() == self.remote_cursors.len() * 2 {
            for (c, p) in self.remote_cursors.iter_mut().zip(moved.chunks(2)) {
                c.anchor = p[0].clone();
                c.head = p[1].clone();
            }
        }
        if let (Some(f), Some(sync)) = (m.get("floor").and_then(Value::as_u64), self.session.sync.as_mut()) {
            sync.set_floor(f);
        }
    }

    fn apply_each(&mut self, changes: &[Value]) {
        for c in changes {
            let rev = c.get("rev").and_then(Value::as_u64);
            let ops = c.pointer("/data/ops").cloned().and_then(|v| serde_json::from_value::<Vec<WordOp>>(v).ok());
            let (Some(rev), Some(ops)) = (rev, ops) else {
                return self.sync_failed("a change from the host could not be read");
            };
            let entry = Entry { rev, base: c.get("baseRev").and_then(Value::as_u64).unwrap_or(0), own: c.get("own").and_then(Value::as_bool) == Some(true), ops };
            if let Err(e) = self.session.sync_receive(&entry) {
                return self.sync_failed(&e.to_string());
            }
        }
    }

    /// The document can no longer be kept in step: stop sending, tell the user.
    fn sync_failed(&mut self, why: &str) {
        log::error!("simultaneous editing stopped: {why}");
        self.session.sync = None;
        self.host_sync.ready = false;
        self.status(format!("Simultaneous editing stopped: {why}. Reopen the document."));
    }

    /// The document as the server has confirmed it, saved, with the `meta` the host stores beside it
    /// (`collab-meta`). Unconfirmed edits stay out of the file. `None` when the page isn't syncing.
    pub fn sync_snapshot(&self) -> Option<Result<(String, Vec<u8>, Value), String>> {
        let sync = self.session.sync.as_ref()?;
        let mut doc = self.session.doc.clone();
        let made = (|| {
            wordcraft_collab::sync_document(sync.confirmed_state(), &mut doc).map_err(|e| e.to_string())?;
            let ids = wordcraft_collab::id_table(sync.confirmed_state(), &doc)?;
            let name = self.default_save_name();
            let password = self.session.password.as_ref().map(wordcraft_engine::Password::as_str);
            let opts = wordcraft_engine::cmd::file::export_options(&self.session, &json!({}));
            let bytes = wordcraft_engine::io::save_bytes_with(&name, &doc, password, &opts)?;
            Ok((name, bytes, json!({ "ids": ids })))
        })();
        Some(made)
    }

    /// Queue the next change and an id lease request, if due.
    fn flush_sync(&mut self) {
        if !self.host_sync.ready {
            return;
        }
        let Some(sync) = self.session.sync.as_mut() else { return };
        if !self.host_sync.lease_out && sync.ids.available() < LEASE_LOW {
            self.host_sync.lease_out = true;
            self.host_sync.outbox.push(json!({ "type": "wordcraft:collab-id-lease", "n": LEASE }));
        }
        if let Some(b) = sync.next_send() {
            self.host_sync.outbox.push(json!({
                "type": "wordcraft:collab-changed",
                "seq": b.seq,
                "region": "doc",
                "payloadKind": "ops",
                "data": { "v": 1, "ops": b.ops },
                "baseRev": b.base,
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two pages on one document: what A sends reaches B through the message shapes the host forwards.
    #[test]
    fn two_pages_exchange_changes_through_host_messages() {
        let page = || WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default());
        let (mut a, mut b) = (page(), page());
        let mut c = page();
        let mut server_rev = 0u64;
        for (x, who) in [(&mut a, "a"), (&mut b, "b")] {
            x.host_opened = true;
            x.host_sync.inbox.push_back(json!({ "type": "open", "sync": true }));
            x.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-sync-state", "rev": 0, "reset": false, "floor": 0 }));
            x.pump_sync();
            assert!(x.session.sync.is_some(), "{who} joined");
            let lease = x.host_sync.outbox.pop().expect("lease request");
            assert_eq!(lease["type"], "wordcraft:collab-id-lease");
            let from = if who == "a" { 1000 } else { 100_000 };
            x.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": from, "count": 4096 }));
            x.pump_sync();
        }
        a.run("text.insert", json!({"text": "hello"})).unwrap();
        a.pump_sync();
        let sent = a.host_sync.outbox.pop().expect("a change goes out");
        assert_eq!(sent["type"], "wordcraft:collab-changed");
        assert_eq!(sent["region"], "doc");
        server_rev += 1;
        let change = |own: bool| json!({ "rev": server_rev, "baseRev": sent["baseRev"], "own": own, "seq": sent["seq"], "data": sent["data"] });
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [change(true)], "floor": 0 }));
        b.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [change(false)], "floor": 0 }));
        a.pump_sync();
        b.pump_sync();
        let text = |x: &WordApp| x.session.doc.body.iter().map(|bl| format!("{bl:?}")).collect::<String>();
        assert!(text(&b).contains("hello"), "b has a's text");
        assert!(!b.session.dirty, "a remote change does not dirty b");
        assert!(a.session.sync.as_ref().is_some_and(|s| !s.has_pending()), "a's change is confirmed");
        // A refused change stops syncing and says so.
        c.host_opened = true;
        c.host_sync.inbox.extend([
            json!({ "type": "open", "sync": true }),
            json!({ "type": "wordcraft:collab-sync-state", "rev": 0, "reset": false, "floor": 0 }),
            json!({ "type": "wordcraft:collab-reject", "seq": 1, "region": "doc", "reason": "invalid" }),
        ]);
        c.pump_sync();
        assert!(c.session.sync.is_none());
        assert!(c.status_msg.as_ref().is_some_and(|(m, _)| m.contains("refused")));
    }
}
