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

/// Ids asked for per lease. Another is asked for when a quarter of the biggest lease received is left.
const LEASE: u64 = 4096;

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
    /// The pages fell out of step and `collab-resync` went out: nothing is applied or sent until the
    /// host's new `collab-sync-state` (reset) arrives.
    resyncing: bool,
    /// Commands that needed ids when the lease ran dry, held until the next lease arrives.
    held: Vec<(String, Value)>,
    /// The server refused more ids (`collab-ids` with `count: 0`): why. No more are asked for.
    lease_denied: Option<String>,
}

/// Commands held at once while waiting for ids (more are refused).
const HELD_MAX: usize = 16;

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
                hs.resyncing = false;
                hs.held.clear();
                hs.lease_denied = None;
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
                let is_reset = m.get("reset").and_then(Value::as_bool) == Some(true);
                if self.host_sync.resyncing && !is_reset {
                    return;
                }
                if is_reset {
                    self.host_sync.resyncing = false;
                }
                let ids = m.pointer("/meta/ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).collect::<Vec<_>>());
                let reset = Reset { rev, floor, ids };
                if is_reset {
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
            Some("wordcraft:collab-apply") if self.host_sync.on => {
                if !self.host_sync.resyncing {
                    self.apply_changes(m);
                }
            }
            Some("wordcraft:collab-reject") if self.host_sync.on => {
                // A refused change will never be confirmed: catch up with the server again (the host stops
                // the page itself after too many resyncs).
                let reason = m.get("reason").and_then(Value::as_str).unwrap_or("unknown");
                self.resync(&format!("the server refused a change ({reason})"));
            }
            Some("wordcraft:collab-ids") => {
                let count = num("count").unwrap_or(0);
                self.host_sync.lease_out = false;
                if count == 0 {
                    // The server has no more ids to give (id space or per-user limit): the held commands are refused.
                    let why = m.get("reason").and_then(Value::as_str).unwrap_or("the server has no more ids to give").to_string();
                    self.host_sync.lease_denied = Some(why.clone());
                    if !self.host_sync.held.is_empty() {
                        let n = std::mem::take(&mut self.host_sync.held).len();
                        self.status(format!("{n} command(s) could not run: {why}."));
                    }
                } else if let (Some(from), Some(sync)) = (num("from"), self.session.sync.as_mut()) {
                    // The grant may be smaller than asked for: only `count` ids are ours.
                    sync.ids.add_lease(from, count);
                    self.host_sync.lease_denied = None;
                    // Run the held commands now that ids are here (one that runs dry again is held again).
                    for (id, params) in std::mem::take(&mut self.host_sync.held) {
                        if let Err(e) = self.run(&id, params) {
                            self.status(e);
                        }
                    }
                }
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
                return self.resync("a change from the host could not be read");
            };
            let entry = Entry { rev, base: c.get("baseRev").and_then(Value::as_u64).unwrap_or(0), own: c.get("own").and_then(Value::as_bool) == Some(true), ops };
            if let Err(e) = self.session.sync_receive(&entry) {
                return self.resync(&e.to_string());
            }
        }
    }

    /// The pages fell out of step (a gap in the revisions, a missing context, a change that does not
    /// fit): ask the host to reload the document from the server (`collab-resync`) and stop feeding the
    /// sync client until the new `collab-sync-state` (reset) arrives. The unconfirmed edits are kept.
    fn resync(&mut self, why: &str) {
        if self.host_sync.resyncing {
            return;
        }
        log::warn!("simultaneous editing out of step: {why}");
        let hs = &mut self.host_sync;
        hs.resyncing = true;
        hs.ready = false;
        hs.outbox.push(json!({ "type": "wordcraft:collab-resync", "reason": why }));
        self.status("Simultaneous editing is catching up with the server.".to_string());
    }

    /// A command just failed: if it was for lack of ids, hold it until the next lease and say so (`true`);
    /// when the server already refused more ids, the failure stands and the reason shows (`false`).
    pub(crate) fn hold_for_ids(&mut self, id: &str, params: &Value) -> bool {
        let Some(sync) = self.session.sync.as_ref() else { return false };
        if !sync.ids.take_starved() {
            return false;
        }
        if let Some(why) = self.host_sync.lease_denied.clone() {
            self.status(format!("{id} could not run: {why}."));
            return false;
        }
        if self.host_sync.held.len() >= HELD_MAX {
            self.status("Too many commands are waiting for ids from the server.".to_string());
            return false;
        }
        self.host_sync.held.push((id.to_string(), params.clone()));
        if !self.host_sync.lease_out {
            self.host_sync.lease_out = true;
            self.host_sync.outbox.push(json!({ "type": "wordcraft:collab-id-lease", "n": LEASE }));
        }
        self.status("Waiting for the server to give out more ids; the command runs as soon as they arrive.".to_string());
        true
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
        if !self.host_sync.lease_out && self.host_sync.lease_denied.is_none() && sync.ids.is_low() {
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
        // A refused change asks for a resync.
        c.host_opened = true;
        c.host_sync.inbox.extend([
            json!({ "type": "open", "sync": true }),
            json!({ "type": "wordcraft:collab-sync-state", "rev": 0, "reset": false, "floor": 0 }),
            json!({ "type": "wordcraft:collab-reject", "seq": 1, "region": "doc", "reason": "invalid" }),
        ]);
        c.pump_sync();
        assert!(c.session.sync.is_some(), "the unconfirmed edits stay until the reset");
        assert!(c.host_sync.outbox.iter().any(|m| m["type"] == "wordcraft:collab-resync" && m["reason"].as_str().is_some_and(|r| r.contains("refused"))));
    }

    fn joined() -> WordApp {
        let mut x = WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default());
        x.host_opened = true;
        x.host_sync.inbox.push_back(json!({ "type": "open", "sync": true }));
        x.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-sync-state", "rev": 0, "reset": false, "floor": 0 }));
        x.pump_sync();
        x.host_sync.outbox.clear();
        x.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 1000, "count": 4096 }));
        x.pump_sync();
        x
    }

    /// A gap in the revisions asks the host for a resync and stops: later changes are not applied or
    /// sent, the unconfirmed edit survives, and the host's reset state starts syncing again.
    #[test]
    fn a_gap_asks_for_a_resync_and_waits_for_the_reset() {
        let mut a = joined();
        a.run("text.insert", json!({"text": "mine"})).unwrap();
        a.pump_sync();
        a.host_sync.outbox.clear();
        // Revision 5 arrives with nothing before it.
        let change = |rev: u64| json!({ "rev": rev, "baseRev": 0, "own": false, "seq": 1, "data": { "v": 1, "ops": [] } });
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [change(5)], "floor": 0 }));
        a.pump_sync();
        let out: Vec<_> = a.host_sync.outbox.drain(..).filter(|m| m["type"] == "wordcraft:collab-resync").collect();
        assert_eq!(out.len(), 1, "one resync request");
        // Further changes are dropped and nothing goes out meanwhile.
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [change(6)], "floor": 0 }));
        a.run("text.insert", json!({"text": "more"})).unwrap();
        a.pump_sync();
        assert!(a.host_sync.outbox.is_empty(), "nothing is sent while resyncing");
        // Typing is not blocked while resyncing: the edit is in the document.
        let text = |a: &WordApp| a.session.doc.body.iter().filter_map(|b| b.as_para().map(|p| p.text.clone())).collect::<String>();
        assert!(text(&a).contains("mine") && text(&a).contains("more"), "input still works while resyncing: {}", text(&a));
        // The host reloads (a fresh snapshot): a reset state without meta (an older snapshot) still starts syncing.
        a.session.sync_old = a.session.sync.take();
        a.session.doc = wordcraft_doc::Document::new();
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-sync-state", "rev": 5, "reset": true, "floor": 5 }));
        a.pump_sync();
        assert!(a.session.sync.is_some(), "syncing again after the reset");
        // The edits typed during the resync are laid back on the reloaded document and sent.
        assert!(text(&a).contains("mine") && text(&a).contains("more"), "edits re-laid after the reset: {}", text(&a));
        assert!(a.host_sync.outbox.iter().any(|m| m["type"] == "wordcraft:collab-changed"), "and sent again");
        assert!(a.host_sync.outbox.iter().all(|m| m["type"] != "wordcraft:collab-resync"));
    }

    fn drain_ids(a: &mut WordApp) {
        while a.session.sync.as_ref().unwrap().ids.take().is_some() {}
        a.session.sync.as_ref().unwrap().ids.clear_starved();
    }
    fn lease_requests(a: &WordApp) -> usize {
        a.host_sync.outbox.iter().filter(|m| m["type"] == "wordcraft:collab-id-lease").count()
    }
    fn status_text(a: &WordApp) -> String {
        a.status_msg.as_ref().map(|s| s.0.clone()).unwrap_or_default()
    }

    /// A new lease is asked for when a quarter of the biggest lease is left, whatever size the server gave.
    #[test]
    fn a_new_lease_is_asked_for_before_the_old_one_runs_out() {
        let mut a = joined();
        a.host_sync.outbox.clear();
        // The joined page holds 4096: nothing is asked for until under 1024 are left.
        for _ in 0..3000 {
            a.session.sync.as_ref().unwrap().ids.take();
        }
        a.pump_sync();
        assert_eq!(lease_requests(&a), 0);
        for _ in 0..100 {
            a.session.sync.as_ref().unwrap().ids.take();
        }
        a.pump_sync();
        assert_eq!(lease_requests(&a), 1, "under a quarter left: ask now");
        // A smaller grant than asked for (count 40) counts as is: the quarter is the biggest lease received.
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 90000, "count": 40 }));
        a.pump_sync();
        assert_eq!(a.session.sync.as_ref().unwrap().ids.available(), 996 + 40);
    }

    /// With no ids left a command that needs one waits for the next lease and then runs; it does not fail.
    #[test]
    fn a_command_waits_for_ids_instead_of_failing() {
        let mut a = joined();
        a.run("text.insert", json!({"text": "word"})).unwrap();
        a.host_sync.outbox.clear();
        drain_ids(&mut a);
        let r = a.run("review.newComment", json!({"text": "note"})).expect("held, not failed");
        assert_eq!(r["pending"], "ids");
        assert!(a.session.doc.comments.is_empty(), "nothing happened yet");
        assert_eq!(lease_requests(&a), 1, "a lease is asked for right away");
        a.pump_sync();
        assert_eq!(lease_requests(&a), 1, "and only once");
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 5000, "count": 4096 }));
        a.pump_sync();
        assert_eq!(a.session.doc.comments.len(), 1, "the held command ran when the ids came");
        assert!(a.host_sync.outbox.iter().any(|m| m["type"] == "wordcraft:collab-changed"));
    }

    /// When the server has no more ids (id space used up or the per-user limit), the held command is refused
    /// with the reason, later ones fail with it, and no more leases are asked for.
    #[test]
    fn a_refused_lease_rejects_the_held_command_with_a_reason() {
        let mut a = joined();
        a.run("text.insert", json!({"text": "word"})).unwrap();
        drain_ids(&mut a);
        assert_eq!(a.run("review.newComment", json!({"text": "note"})).unwrap()["pending"], "ids");
        a.host_sync.outbox.clear();
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 0, "count": 0, "reason": "id-exhausted" }));
        a.pump_sync();
        assert!(a.session.doc.comments.is_empty(), "the held command was refused");
        assert!(status_text(&a).contains("id-exhausted"), "the reason is shown: {}", status_text(&a));
        assert!(a.run("review.newComment", json!({"text": "again"})).is_err(), "later ones fail instead of waiting");
        assert!(status_text(&a).contains("id-exhausted"));
        a.pump_sync();
        assert_eq!(lease_requests(&a), 0, "no more leases are asked for");
        // Typing needs no ids and goes on.
        a.run("text.insert", json!({"text": "x"})).unwrap();
    }
}
