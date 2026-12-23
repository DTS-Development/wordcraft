//! Simultaneous editing on the host bridge (open option `sync`): the messages between the page
//! and the host, in order, drive the open document's [`wordcraft_collab::WordSync`].
//!
//! From the host (kept in order, handled once the host's document is open): `collab-sync-state`
//! `{ rev, reset, floor }`, `collab-apply` `{ changes: [{ rev, baseRev, own?, data: { v, ops } }], floor? }`,
//! `collab-ids` `{ from, count }`, `collab-reject` `{ seq, reason }`, and an `open` marker the bridge adds for each
//! `wordcraft:open` (`{ type: "open", sync }`). To the host: `collab-changed`, `collab-id-lease`, `collab-resync`.

use crate::WordApp;
use crate::remote_cursors::At;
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
    /// The snapshot's whole `meta`: also the part ids and comment values to put back on the read document.
    meta: Value,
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
    /// A temporary refusal (`rate`, `store`): ask again at this time (ms), once.
    lease_retry_at: Option<f64>,
    lease_retried: bool,
    /// Grants in a row that began at or below the document's largest id (not used, asked for again).
    low_grants: u8,
    /// The revision a `stale` refusal was last answered at (by sending the bundle again). Refused again at the same
    /// one means re-sending cannot help: the page resyncs instead. Cleared when my bundle is ordered.
    stale_at: Option<u64>,
    /// Ops per bundle after `invalid`/`limit` refusals (half the refused bundle each time); `None` is [`MAX_BUNDLE_OPS`]. Back to it when
    /// my bundle is ordered.
    ops_cap: Option<usize>,
    /// After such a refusal nothing goes out until this time (ms).
    hold_until: Option<f64>,
}

/// Ops in one bundle at most (the server takes 2,000; moving a bundle over others' changes costs more the longer it is).
const MAX_BUNDLE_OPS: usize = 1_000;

/// A bundle's ops in JSON at most (the server refuses a change over 1 MiB).
const MAX_BUNDLE_BYTES: usize = 960 * 1024;

/// Wait before sending again after an `invalid`/`limit` refusal.
const REFUSED_RETRY_MS: f64 = 5000.0;

/// Wait before asking again after a temporary refusal.
const LEASE_RETRY_MS: f64 = 3000.0;

/// Commands held at once while waiting for ids (more are refused).
const HELD_MAX: usize = 16;

/// Asks again this many times when a grant starts at or below the document's largest id.
const LOW_GRANT_RETRIES: u8 = 2;

/// Which save the host asks for with `request-bytes` `save`, from its `snapshot` and `local` flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostSave {
    /// No flag: the user's save. It counts as saved (while syncing, the file holds the confirmed revision).
    User,
    /// `snapshot: true`: the server's copy of the room. Nothing is marked saved.
    Snapshot,
    /// `local: true`: the document as shown, unconfirmed edits included (to keep them when
    /// simultaneous editing stopped). Nothing is marked saved.
    Local,
}

impl HostSave {
    /// Both flags at once is refused with `invalid-argument`.
    pub fn from_flags(snapshot: bool, local: bool) -> Result<Self, &'static str> {
        match (snapshot, local) {
            (true, true) => Err("invalid-argument"),
            (true, false) => Ok(Self::Snapshot),
            (false, true) => Ok(Self::Local),
            (false, false) => Ok(Self::User),
        }
    }
}

impl WordApp {
    /// Handle the host's sync messages, then queue what goes out. Cheap when sync is not in use.
    pub fn pump_sync(&mut self) {
        if let Some(why) = self.session.sync_diverged.take() {
            self.resync(&format!("a local edit no longer fits the sync state: {why}"));
        }
        while self.host_document_ready() {
            let Some(m) = self.host_sync.inbox.pop_front() else { break };
            self.handle_sync(&m);
        }
        // Opened for simultaneous editing and not connected yet: edits wait for the sync state.
        self.session.sync_waiting = self.host_sync.on && self.session.sync.is_none();
        self.flush_sync();
    }

    fn handle_sync(&mut self, m: &Value) {
        let num = |k: &str| m.get(k).and_then(Value::as_u64);
        match m.get("type").and_then(Value::as_str) {
            Some("open") => {
                let hs = &mut self.host_sync;
                // Still syncing here means the document in step was kept: the open failed, or a resync's reset was
                // already laid on the reloaded document. Its state stays as it is.
                if self.session.sync.is_none() {
                    hs.ready = false;
                    hs.lease_out = false;
                    hs.resyncing = false;
                    hs.held.clear();
                    hs.lease_denied = None;
                    hs.lease_retry_at = None;
                    hs.lease_retried = false;
                    hs.stale_at = None;
                    hs.ops_cap = None;
                    hs.hold_until = None;
                }
                let had = self.session.sync.is_some() || hs.reset_pending.is_some();
                hs.on = m.get("sync").and_then(Value::as_bool) == Some(true) || had;
                // Only a resync's reload (its reset state waiting) carries the last document's sync state over; any
                // other open drops it, so one document's unconfirmed edits never land on another.
                match hs.reset_pending.take() {
                    Some(r) if hs.on => self.start_or_reset_sync(r),
                    _ => self.session.sync_old = None,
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
                let meta = m.get("meta").cloned().unwrap_or(Value::Null);
                let reset = Reset { rev, floor, ids, meta };
                if is_reset {
                    if self.session.sync_old.is_some() {
                        // The reload already replaced the document.
                        self.start_or_reset_sync(reset);
                    } else {
                        self.host_sync.reset_pending = Some(reset);
                    }
                } else {
                    if self.session.sync.is_none() {
                        // A first state starts afresh: nothing of an earlier document is carried over.
                        self.session.sync_old = None;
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
                let reason = m.get("reason").and_then(Value::as_str).unwrap_or("unknown");
                if reason == "stale" {
                    return self.on_stale(num("seq"));
                }
                if matches!(reason, "invalid" | "limit") {
                    return self.on_refused(num("seq"), reason);
                }
                // Any other refused change will never be confirmed: catch up with the server again (the host
                // stops the page itself after too many resyncs).
                self.resync(&format!("the server refused a change ({reason})"));
            }
            Some("wordcraft:collab-ids") => {
                let count = num("count").unwrap_or(0);
                self.host_sync.lease_out = false;
                if count == 0 {
                    // The server refused the lease (`error`, with a machine-readable `code`).
                    let code = m.get("code").and_then(Value::as_str).unwrap_or("unknown");
                    let detail = m.get("error").and_then(Value::as_str).unwrap_or("the server gave no ids");
                    let why = match code {
                        "exhausted" => tl!("the document has no more ids to give out").to_string(),
                        "user-cap" => tl!("you have used up your share of ids in this document").to_string(),
                        "view-role" => tl!("this page is view-only").to_string(),
                        "min-from" => tl!("the document's ids are too far ahead for the server to give out more").to_string(),
                        _ => detail.to_string(),
                    };
                    let temporary = matches!(code, "rate" | "store");
                    if temporary && !self.host_sync.lease_retried {
                        // Once more in a few seconds; the held commands keep waiting.
                        self.host_sync.lease_retried = true;
                        self.host_sync.lease_retry_at = Some(crate::now_ms() + LEASE_RETRY_MS);
                    } else {
                        // Permanent (no more asking), or the retry failed too (asked again later by the usual rule).
                        if !temporary {
                            self.host_sync.lease_denied = Some(why.clone());
                        }
                        let n = std::mem::take(&mut self.host_sync.held).len();
                        if n > 0 {
                            self.status(crate::i18n::fmt(tl!("{n} command(s) could not run: {why}."), &[("n", &n.to_string()), ("why", &why)]));
                        }
                    }
                } else if let (Some(from), Some(sync)) = (num("from"), self.session.sync.as_ref()) {
                    // A grant that starts at or below an id the document already has could collide with it:
                    // not used, asked for again with the document's largest id as `minFrom` (twice at most).
                    let largest = wordcraft_collab::max_id(sync.local_state(), &self.session.doc);
                    if from <= largest {
                        self.host_sync.low_grants += 1;
                        if self.host_sync.low_grants <= LOW_GRANT_RETRIES {
                            self.ask_lease();
                        } else {
                            let why = tl!("the server gave ids that the document already uses").to_string();
                            self.host_sync.lease_denied = Some(why.clone());
                            let n = std::mem::take(&mut self.host_sync.held).len();
                            if n > 0 {
                                self.status(crate::i18n::fmt(tl!("{n} command(s) could not run: {why}."), &[("n", &n.to_string()), ("why", &why)]));
                            }
                        }
                        return;
                    }
                    self.host_sync.low_grants = 0;
                    let Some(sync) = self.session.sync.as_mut() else { return };
                    // The grant may be smaller than asked for: only `count` ids are ours.
                    sync.ids.add_lease(from, count);
                    self.host_sync.lease_denied = None;
                    self.host_sync.lease_retried = false;
                    self.host_sync.lease_retry_at = None;
                    // Run the held commands now that ids are here (one that runs dry again is held again).
                    for (id, params) in std::mem::take(&mut self.host_sync.held) {
                        if let Err(e) = self.run(&id, params) {
                            self.status(crate::i18n::engine_error(&e));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// My bundle was refused as `stale` (based on a revision too far back for the server: its floor, or the cost of
    /// moving it over the changes since). It goes out again at once as a new bundle on the revision the page has now;
    /// refused so again from the same revision, the page resyncs. A refusal naming a bundle no longer in flight is ignored.
    fn on_stale(&mut self, seq: Option<u64>) {
        if self.host_sync.resyncing {
            return;
        }
        let Some(sync) = self.session.sync.as_mut() else { return };
        let Some(out) = sync.resend().map(|b| b.seq) else { return };
        if seq.is_some_and(|s| s != out) {
            return;
        }
        let at = sync.rev();
        if self.host_sync.stale_at == Some(at) {
            self.host_sync.stale_at = None;
            return self.resync("the server refused a change as stale twice at the same revision");
        }
        self.host_sync.stale_at = Some(at);
        sync.requeue();
        self.status(tl!("A change was sent too late and is sent again.").to_string());
    }

    /// My bundle was refused as `invalid` (too many ops) or `limit` (too large): the same bundle would be refused again,
    /// so after a pause the edits go out in bundles half the size. A single op refused again resyncs. A refusal naming a
    /// bundle no longer in flight is ignored.
    fn on_refused(&mut self, seq: Option<u64>, reason: &str) {
        if self.host_sync.resyncing {
            return;
        }
        let Some(sync) = self.session.sync.as_mut() else { return };
        let Some((out, n)) = sync.resend().map(|b| (b.seq, b.ops.len())) else { return };
        if seq.is_some_and(|s| s != out) {
            return;
        }
        // Halved from the refused bundle's size (it may be far below the most allowed), so one op alone is reached soon.
        let cap = self.host_sync.ops_cap.unwrap_or(MAX_BUNDLE_OPS).min(n);
        if cap <= 1 {
            return self.resync(&format!("the server refused a change whatever its size ({reason})"));
        }
        sync.requeue();
        self.host_sync.ops_cap = Some((cap / 2).max(1));
        self.host_sync.hold_until = Some(crate::now_ms() + REFUSED_RETRY_MS);
        self.status(if reason == "limit" { tl!("A change was too large to share; it is tried again shortly.") } else { tl!("A change couldn't be shared; it is tried again shortly.") }.to_string());
    }

    /// When the page should look at simultaneous editing again (a retry is due), in ms from now.
    pub fn sync_wake_in(&self) -> Option<f64> {
        let hs = &self.host_sync;
        let at = [hs.hold_until, hs.lease_retry_at].into_iter().flatten().reduce(f64::min)?;
        Some((at - crate::now_ms()).max(0.0))
    }

    /// The document is the one at saved revision `rev`: start syncing it, or carry the earlier
    /// sync state (unconfirmed edits) over onto it.
    fn start_or_reset_sync(&mut self, r: Reset) {
        let Reset { rev, floor, ids, meta } = r;
        // The read file renumbered its parts: put the room's ids back before the state is built from it.
        self.session.restore_snapshot_meta(&meta);
        let hidden = meta.get("hidden");
        let result = match self.session.sync_old.take() {
            Some(old) => self
                .session
                .sync_reset_with(old, rev, ids.as_deref(), hidden)
                .map(|(lost, refused)| {
                    if let Some(why) = refused {
                        log::warn!("sync reset: the snapshot's hidden state was not laid on: {why}");
                    }
                    if lost > 0 {
                        log::warn!("sync reset: {lost} unconfirmed edit(s) could not be kept");
                        self.status(crate::i18n::fmt(tl!("{lost} edit(s) could not be kept while catching up with the server."), &[("lost", &lost.to_string())]));
                    }
                })
                .map_err(|e| e.to_string()),
            None => match ids.as_deref() {
                Some(t) => self.session.enable_sync_with_ids(rev, 0, t),
                None => self.session.enable_sync(rev, 0),
            }
            .map(|()| {
                if let Some(Err(why)) = hidden.map(|h| self.session.add_sync_hidden(h)) {
                    log::warn!("sync start: the snapshot's hidden state was not laid on: {why}");
                }
            }),
        };
        match result {
            Ok(()) => {
                if let (Some(f), Some(sync)) = (floor, self.session.sync.as_mut()) {
                    sync.welcome_floor(f);
                }
                self.host_sync.stale_at = None;
                self.host_sync.ops_cap = None;
                self.host_sync.hold_until = None;
                self.host_sync.ready = true;
            }
            Err(e) => self.sync_failed(&e),
        }
    }

    fn apply_changes(&mut self, m: &Value) {
        let Some(changes) = m.get("changes").and_then(Value::as_array) else { return };
        // A draft whose comment this page deleted itself goes quietly, as it did before; only the ones the
        // others' changes orphan are reported.
        crate::panes::drop_orphan_replies(self);
        self.apply_each(changes);
        if crate::panes::drop_orphan_replies(self) {
            self.status(tl!("Someone else deleted the comment, so the reply you were writing could not be saved.").to_string());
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
            let own = entry.own;
            // The others' places move with the edits too (the caret and selection do inside the session), each
            // only with the edits it does not count yet.
            let moved: Vec<usize> = (0..self.remote_cursors.len()).filter(|&i| At::moved_by(self.remote_cursors[i].at, rev)).collect();
            self.session.sync_track = moved.iter().flat_map(|&i| [self.remote_cursors[i].anchor.clone(), self.remote_cursors[i].head.clone()]).collect();
            let received = self.session.sync_receive(&entry);
            let places = std::mem::take(&mut self.session.sync_track);
            if places.len() == moved.len() * 2 {
                for (&i, p) in moved.iter().zip(places.chunks(2)) {
                    self.remote_cursors[i].anchor = p[0].clone();
                    self.remote_cursors[i].head = p[1].clone();
                }
            }
            if let Err(e) = received {
                return self.resync(&e.to_string());
            }
            if own {
                self.host_sync.stale_at = None;
                self.host_sync.ops_cap = None;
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
        self.status(tl!("Simultaneous editing is catching up with the server.").to_string());
    }

    /// A command just failed: if it was for lack of ids, hold it until the next lease and say so (`true`);
    /// when the server already refused more ids, the failure stands and the reason shows (`false`).
    pub(crate) fn hold_for_ids(&mut self, id: &str, params: &Value) -> bool {
        let Some(sync) = self.session.sync.as_ref() else { return false };
        if !sync.ids.take_starved() {
            return false;
        }
        if let Some(why) = self.host_sync.lease_denied.clone() {
            // Named as the ribbon and menus name it.
            let name = self.session.registry.get(id).map_or_else(|| id.to_string(), |spec| crate::i18n::tc(spec.id, spec.label).to_string());
            self.status(crate::i18n::fmt(tl!("{id} could not run: {why}."), &[("id", &name), ("why", &why)]));
            return false;
        }
        if self.host_sync.held.len() >= HELD_MAX {
            self.status(tl!("Too many commands are waiting for ids from the server.").to_string());
            return false;
        }
        self.host_sync.held.push((id.to_string(), params.clone()));
        if !self.host_sync.lease_out && self.host_sync.lease_retry_at.is_none() {
            self.ask_lease();
        }
        self.status(tl!("Waiting for the server to give out more ids; the command runs as soon as they arrive.").to_string());
        true
    }

    /// Ask the host for an id lease, with the document's largest id as `minFrom` (the server gives ids above it).
    fn ask_lease(&mut self) {
        let min_from = self.session.sync.as_ref().map_or(0, |s| wordcraft_collab::max_id(s.local_state(), &self.session.doc)).min(u64::from(u32::MAX));
        self.host_sync.lease_out = true;
        self.host_sync.outbox.push(json!({ "type": "wordcraft:collab-id-lease", "n": LEASE, "minFrom": min_from }));
    }

    /// The sync state could not be made for this document: drop it and ask the host to reload (a resync).
    fn sync_failed(&mut self, why: &str) {
        log::error!("simultaneous editing stopped: {why}");
        self.session.sync = None;
        self.session.sync_old = None;
        self.host_sync.ready = false;
        // The host hears it as a resync: it reloads the server's copy (whose reset starts afresh) and stops the page
        // itself when that keeps failing.
        self.host_sync.resyncing = false;
        self.resync(why);
    }

    /// A save the host asked for while syncing: the confirmed snapshot (see `sync_snapshot`). The
    /// server's own request for a snapshot (`snapshot`) leaves the unsaved-changes state alone; the
    /// user's save counts the document as saved, as File › Save does. `None` when not syncing.
    pub fn sync_save(&mut self, snapshot: bool) -> Option<Result<(String, Vec<u8>, Value, u64), String>> {
        let made = self.sync_snapshot()?;
        if made.is_ok() && !snapshot {
            self.session.dirty = false;
        }
        Some(made)
    }

    /// The document as the server has confirmed it, saved, with the `meta` the host stores beside it
    /// (`collab-meta`). Unconfirmed edits stay out of the file. `None` when the page isn't syncing.
    pub fn sync_snapshot(&self) -> Option<Result<(String, Vec<u8>, Value, u64), String>> {
        let rev = self.session.sync.as_ref()?.rev();
        let name = self.default_save_name();
        let opts = wordcraft_engine::cmd::file::export_options(&self.session, &json!({}));
        // `rev`: the confirmed revision these bytes hold (made in one go, so no change slips in between).
        Some(self.session.sync_snapshot(&name, &opts)?.map(|(bytes, meta)| (name, bytes, meta, rev)))
    }

    /// Queue the next change and an id lease request, if due.
    fn flush_sync(&mut self) {
        if !self.host_sync.ready {
            return;
        }
        let Some(low) = self.session.sync.as_ref().map(|s| s.ids.is_low()) else { return };
        let retry_due = self.host_sync.lease_retry_at.is_some_and(|t| crate::now_ms() >= t);
        if retry_due {
            self.host_sync.lease_retry_at = None;
        }
        if !self.host_sync.lease_out && self.host_sync.lease_denied.is_none() && self.host_sync.lease_retry_at.is_none() && (retry_due || (low && !self.host_sync.lease_retried)) {
            self.ask_lease();
        }
        if self.host_sync.hold_until.is_some_and(|t| crate::now_ms() < t) {
            return;
        }
        self.host_sync.hold_until = None;
        let cap = self.host_sync.ops_cap.unwrap_or(MAX_BUNDLE_OPS);
        let Some(sync) = self.session.sync.as_mut() else { return };
        if let Some(b) = sync.next_send_capped(cap, MAX_BUNDLE_BYTES) {
            self.host_sync.outbox.push(json!({
                "type": "wordcraft:collab-changed",
                "seq": b.seq,
                "region": "doc",
                "kind": "ops",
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
        // The keys the bridge reads (craft-bridge messages.ts, `collab-changed`): the payload kind is `kind`.
        let keys: Vec<&str> = sent.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["baseRev", "data", "kind", "region", "seq", "type"]);
        assert_eq!(sent["kind"], "ops");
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
        // A change refused for another reason than its size or age asks for a resync.
        c.host_opened = true;
        c.host_sync.inbox.extend([
            json!({ "type": "open", "sync": true }),
            json!({ "type": "wordcraft:collab-sync-state", "rev": 0, "reset": false, "floor": 0 }),
            json!({ "type": "wordcraft:collab-reject", "seq": 1, "region": "doc", "reason": "role" }),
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

    /// The same edits made in Korean, English and Japanese save the same bytes and send the others the
    /// same changes, with the words the interface puts into a document in Korean.
    #[test]
    fn documents_and_changes_do_not_follow_the_interface_language() {
        if !crate::test_alone::alone(concat!(module_path!(), "::documents_and_changes_do_not_follow_the_interface_language")) {
            return;
        }
        let made = |code: &str| {
            let mut a = joined();
            a.session.lock_to_host();
            a.ui.language = code.into();
            let ctx = egui::Context::default();
            let frame = |a: &mut WordApp| ctx.run_ui(Default::default(), |ui| a.logic(ui.ctx())).drop_without_applying_deltas();
            frame(&mut a);
            assert_eq!(crate::i18n::current().code(), code);
            let name = a.snapshot_bytes().unwrap().0;
            a.run("text.insert", json!({"text": "가나다 漢字 abc"})).unwrap();
            a.run("para.style", json!({"style": "Heading1"})).unwrap();
            a.run("text.newParagraph", json!({})).unwrap();
            a.run("insert.table", json!({"rows": 2, "cols": 2})).unwrap();
            a.run("caret.docEnd", json!({})).unwrap();
            let mark = crate::dialogs_refs::MarkForm {
                entry: "가나다".into(),
                option: "see".into(),
                see: crate::dialogs_refs::MarkForm::read(&a).see + "x",
                ..crate::dialogs_refs::MarkForm::read(&a)
            };
            a.run("references.markEntry", mark.params(false)).unwrap();
            a.run("insert.chart", json!({"type": "column"})).unwrap();
            a.run("chart.title", json!({"text": crate::ribbon::new_chart_title()})).unwrap();
            let mut data = crate::dialogs_chart::ChartDataForm::new(&a).unwrap();
            data.add_row();
            data.add_series();
            a.run("chart.editData", data.params().unwrap()).unwrap();
            // A symbol in a font picked from the list by the name shown there.
            let shown = a.previews.font_shown("NanumGothic");
            assert!(a.previews.families().contains(&shown), "{shown}");
            let font = a.previews.font_stored(&shown);
            assert_eq!(a.previews.font_shown(&font), shown, "the list shows the stored font");
            a.run("insert.symbol", json!({"char": "※", "font": font})).unwrap();
            a.run("references.caption", json!({"label": "Table", "text": "漢字 25℃ ※"})).unwrap();
            // Where everything lands on the pages, hanja and symbols included.
            let layout = format!("{:?}", a.session.layout().pages);
            let Some(crate::dialogs::Dialog::Font { asian, .. }) = crate::dialogs::Dialog::open("font", &mut a) else { panic!("no Font dialog") };
            frame(&mut a);
            let sent = changed(&mut a);
            let fonts_korean = a.fonts_korean;
            crate::i18n::set_current(crate::i18n::Lang::EN);
            crate::i18n::set_document(None);
            (fonts_korean, name, asian, sent, a.snapshot_bytes().unwrap().1, layout)
        };
        // Where installed fonts are still found by name (not on macOS, see `alone`), the first document
        // loads those it asks for and the ones after it can use them: it is not compared.
        made("ko");
        let db = wordcraft_fonts::FontDb::global();
        let fonts = || (db.generation(), db.loaded_font_bytes());
        let before = fonts();
        let [ko, en, ja] = ["ko", "en", "ja"].map(made);
        assert_eq!(fonts(), before, "one language loads fonts the others don't");
        assert_eq!((ko.0, ko.1.as_str(), ko.2), (true, "문서1.docx", true));
        #[cfg(target_os = "macos")]
        assert!(ko.5.contains("FontFace(BIZ UDPGothic"), "no hanja drawn by the Japanese face is compared");
        let sent = serde_json::to_string(&ko.3).unwrap();
        for word in ["차트 제목", "범주 ", "계열 ", "참조 x"] {
            assert!(sent.contains(word), "{word}: {sent}");
        }
        for (code, other) in [("en", en), ("ja", ja)] {
            assert_eq!(other.0, code == "en", "only Japanese puts the Japanese face first");
            assert_eq!((&other.1, other.2), (&ko.1, ko.2), "{code}");
            assert_eq!(other.3, ko.3, "{code}: the changes differ");
            assert!(other.4 == ko.4, "{code}: the saved file differs");
            assert!(other.5 == ko.5, "{code}: the layout differs");
        }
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

    fn changed(a: &mut WordApp) -> Vec<Value> {
        a.host_sync.outbox.drain(..).filter(|m| m["type"] == "wordcraft:collab-changed").collect()
    }
    fn resyncs(a: &WordApp) -> usize {
        a.host_sync.outbox.iter().filter(|m| m["type"] == "wordcraft:collab-resync").count()
    }
    fn stale(m: &Value) -> Value {
        json!({ "type": "wordcraft:collab-reject", "seq": m["seq"], "region": "doc", "reason": "stale" })
    }
    fn entry(rev: u64, sent: &Value, own: bool) -> Value {
        json!({ "type": "wordcraft:collab-apply", "changes": [{ "rev": rev, "baseRev": sent["baseRev"], "own": own, "seq": sent["seq"], "data": sent["data"] }], "floor": 0 })
    }
    fn body_text(x: &WordApp) -> String {
        x.session.doc.body.iter().filter_map(|b| b.as_para().map(|p| p.text.clone())).collect()
    }

    /// A bundle refused as `stale` (the server's transform budget or floor) goes out again at once as a new bundle
    /// on the revision the page has now, with no resync; the server orders it and both pages end the same.
    #[test]
    fn a_stale_bundle_is_sent_again_from_the_current_revision() {
        let (mut a, mut b) = (joined(), joined());
        a.host_sync.outbox.clear();
        b.host_sync.outbox.clear();
        a.run("text.insert", json!({"text": "mine "})).unwrap();
        a.pump_sync();
        let first = changed(&mut a).pop().expect("a's bundle");
        assert_eq!(first["baseRev"], 0);
        // b's change is ordered first (rev 1); a's bundle on rev 0 is refused as stale.
        b.run("text.insert", json!({"text": "theirs"})).unwrap();
        b.pump_sync();
        let theirs = changed(&mut b).pop().expect("b's bundle");
        a.host_sync.inbox.push_back(entry(1, &theirs, false));
        b.host_sync.inbox.push_back(entry(1, &theirs, true));
        a.host_sync.inbox.push_back(stale(&first));
        a.pump_sync();
        b.pump_sync();
        assert_eq!(resyncs(&a), 0, "a stale refusal does not resync");
        let again = changed(&mut a).pop().expect("sent again at once");
        assert_eq!(again["baseRev"], 1, "from the revision the page has now");
        assert!(again["seq"].as_u64() > first["seq"].as_u64(), "as a new bundle");
        // The server orders it as rev 2: both pages hold both edits and a has nothing pending.
        a.host_sync.inbox.push_back(entry(2, &again, true));
        b.host_sync.inbox.push_back(entry(2, &again, false));
        a.pump_sync();
        b.pump_sync();
        assert!(a.session.sync.as_ref().is_some_and(|s| !s.has_pending() && s.rev() == 2));
        assert!(body_text(&b).contains("mine") && body_text(&b).contains("theirs"), "{}", body_text(&b));
        assert_eq!(body_text(&a), body_text(&b));
        assert_eq!(resyncs(&a) + resyncs(&b), 0);
    }

    /// After a stale bundle is sent again, someone else's change based on an older revision still comes in (the
    /// transform log is kept), with no resync.
    #[test]
    fn a_change_on_an_older_revision_after_a_stale_resend_is_taken_in() {
        let mut a = joined();
        a.run("text.insert", json!({"text": "mine"})).unwrap();
        a.pump_sync();
        let m1 = changed(&mut a).pop().unwrap();
        let on = |base: u64| json!({ "baseRev": base, "seq": 9, "data": { "v": 1, "ops": [] } });
        a.host_sync.inbox.push_back(entry(1, &on(0), false));
        a.host_sync.inbox.push_back(stale(&m1));
        a.pump_sync();
        assert_eq!(changed(&mut a).pop().expect("sent again")["baseRev"], 1);
        // Rev 2 was written by someone on rev 0: moving it needs rev 1 from the log.
        a.host_sync.inbox.push_back(entry(2, &on(0), false));
        a.pump_sync();
        assert_eq!(resyncs(&a), 0, "{:?}", a.host_sync.outbox);
        assert_eq!(a.session.sync.as_ref().unwrap().rev(), 2);
        assert!(body_text(&a).contains("mine"));
    }

    /// Refused as `stale` again from the same revision: the page resyncs (once). A refusal after the revision moved
    /// is sent again instead; a refusal for a bundle no longer in flight is ignored.
    #[test]
    fn a_second_stale_at_the_same_revision_asks_for_a_resync() {
        let mut a = joined();
        a.run("text.insert", json!({"text": "mine"})).unwrap();
        a.pump_sync();
        let m1 = changed(&mut a).pop().unwrap();
        a.host_sync.inbox.push_back(stale(&m1));
        a.pump_sync();
        let m2 = changed(&mut a).pop().expect("sent again");
        // A late refusal naming the old bundle does nothing.
        a.host_sync.inbox.push_back(stale(&m1));
        a.pump_sync();
        assert_eq!(resyncs(&a), 0);
        assert!(changed(&mut a).is_empty());
        // Someone else's change moves the page to rev 1: the next stale is answered by sending again.
        let empty = json!({ "baseRev": 0, "seq": 9, "data": { "v": 1, "ops": [] } });
        a.host_sync.inbox.push_back(entry(1, &empty, false));
        a.host_sync.inbox.push_back(stale(&m2));
        a.pump_sync();
        assert_eq!(resyncs(&a), 0, "the revision moved: sent again");
        let m3 = changed(&mut a).pop().expect("sent again");
        assert_eq!(m3["baseRev"], 1);
        // Refused again at rev 1: resync, and nothing goes out until the reset.
        a.host_sync.inbox.push_back(stale(&m3));
        a.pump_sync();
        assert_eq!(resyncs(&a), 1);
        assert!(changed(&mut a).is_empty());
        assert!(body_text(&a).contains("mine"), "the edit stays for the reset");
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

    /// Typing before the first sync state is refused, and the status line says why in the interface
    /// language, not as the engine's English `not available: …`.
    #[test]
    fn the_connecting_refusal_is_shown_translated() {
        let mut a = WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default());
        a.host_opened = true;
        a.host_sync.inbox.push_back(json!({ "type": "open", "sync": true }));
        a.pump_sync();
        assert!(a.session.sync_waiting);
        crate::i18n::set_current(crate::i18n::Lang::from_code("ko").unwrap());
        let r = a.run("text.insert", json!({"text": "Q"}));
        let shown = status_text(&a);
        crate::i18n::set_current(crate::i18n::Lang::EN);
        assert!(r.is_err() && !body_text(&a).contains('Q'), "{r:?}");
        assert_eq!(shown, "공동 편집에 연결하는 중입니다. 연결되면 편집할 수 있습니다.");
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
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 0, "count": 0, "error": "id-exhausted: no ids left", "code": "exhausted" }));
        a.pump_sync();
        assert!(a.session.doc.comments.is_empty(), "the held command was refused");
        assert!(status_text(&a).contains("no more ids"), "the reason is shown: {}", status_text(&a));
        assert!(a.run("review.newComment", json!({"text": "again"})).is_err(), "later ones fail instead of waiting");
        assert!(status_text(&a).contains("no more ids"));
        a.pump_sync();
        assert_eq!(lease_requests(&a), 0, "no more leases are asked for");
        // Typing needs no ids and goes on.
        a.run("text.insert", json!({"text": "x"})).unwrap();
    }

    /// Your own cap and an unknown code are permanent too; the message says which.
    #[test]
    fn a_user_cap_is_permanent_and_says_so() {
        let mut a = joined();
        a.run("text.insert", json!({"text": "word"})).unwrap();
        drain_ids(&mut a);
        assert_eq!(a.run("review.newComment", json!({"text": "note"})).unwrap()["pending"], "ids");
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 0, "count": 0, "error": "cap", "code": "user-cap" }));
        a.pump_sync();
        assert!(status_text(&a).contains("your share"), "{}", status_text(&a));
        a.host_sync.outbox.clear();
        a.pump_sync();
        assert_eq!(lease_requests(&a), 0);
    }

    /// A temporary refusal (`rate`, `store`) is asked again once after a pause; the command keeps waiting and
    /// then runs. A second refusal rejects it.
    #[test]
    fn a_temporary_refusal_is_retried_once() {
        let mut a = joined();
        a.run("text.insert", json!({"text": "word"})).unwrap();
        drain_ids(&mut a);
        assert_eq!(a.run("review.newComment", json!({"text": "note"})).unwrap()["pending"], "ids");
        a.host_sync.outbox.clear();
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 0, "count": 0, "error": "slow down", "code": "rate" }));
        a.pump_sync();
        assert_eq!(lease_requests(&a), 0, "not at once");
        assert!(a.session.doc.comments.is_empty() && status_text(&a).contains("Waiting"), "the command keeps waiting");
        a.host_sync.lease_retry_at = Some(0.0);
        a.pump_sync();
        assert_eq!(lease_requests(&a), 1, "asked again after the pause");
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 7000, "count": 4096 }));
        a.pump_sync();
        assert_eq!(a.session.doc.comments.len(), 1, "it ran once the ids came");
        // Refused twice in a row: rejected, with the server's words.
        drain_ids(&mut a);
        assert_eq!(a.run("review.newComment", json!({"text": "two"})).unwrap()["pending"], "ids");
        for _ in 0..2 {
            a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 0, "count": 0, "error": "store down", "code": "store" }));
            a.pump_sync();
            a.host_sync.lease_retry_at = None;
        }
        assert_eq!(a.session.doc.comments.len(), 1);
        assert!(status_text(&a).contains("store down"), "{}", status_text(&a));
    }

    /// A `collab-apply` with no changes still carries the floor; the saved bytes name the confirmed revision.
    #[test]
    fn floor_alone_is_taken_and_snapshots_name_their_revision() {
        let mut a = joined();
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [], "floor": 0 }));
        a.pump_sync();
        assert!(!a.host_sync.resyncing);
        let change = |rev: u64| json!({ "rev": rev, "baseRev": rev - 1, "own": false, "seq": 1, "data": { "v": 1, "ops": [] } });
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [change(1), change(2)], "floor": 1 }));
        a.pump_sync();
        let (_, _, meta, rev) = a.sync_snapshot().unwrap().unwrap();
        assert_eq!(rev, 2, "the snapshot is of the revision the page has confirmed");
        assert!(meta.get("ids").is_some());
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [change(3)], "floor": 2 }));
        a.pump_sync();
        assert_eq!(a.sync_snapshot().unwrap().unwrap().3, 3);
    }

    /// A document that already has ids sends its largest one as `minFrom`; a grant that starts at or below it
    /// is not used and asked for again; a grant above it is used.
    #[test]
    fn a_grant_below_the_documents_ids_is_not_used_and_is_asked_for_again() {
        let mut a = joined();
        a.session.doc.numbering.nums.push(wordcraft_doc::numbering::Num { id: 5000, ..Default::default() });
        drain_ids(&mut a);
        a.host_sync.outbox.clear();
        assert_eq!(a.run("review.newComment", json!({"text": "note"})).unwrap()["pending"], "ids");
        let ask = |a: &WordApp| a.host_sync.outbox.iter().rev().find(|m| m["type"] == "wordcraft:collab-id-lease").cloned().expect("asked");
        assert_eq!(ask(&a)["minFrom"], 5000, "the document's largest id goes with the request");
        // A small grant that begins at 100 (below 5000) is refused and asked for again, with nothing taken.
        a.host_sync.outbox.clear();
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 100, "count": 40 }));
        a.pump_sync();
        assert_eq!(a.session.sync.as_ref().unwrap().ids.available(), 0, "the low grant is not used");
        assert_eq!(lease_requests(&a), 1);
        assert_eq!(ask(&a)["minFrom"], 5000);
        // One above 5000 is used and the held command runs.
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 5001, "count": 40 }));
        a.pump_sync();
        assert!(a.session.sync.as_ref().unwrap().ids.available() > 0);
        assert_eq!(a.session.doc.comments.len(), 1, "the held command ran on the new ids");
    }

    /// Grants that keep starting below the document's ids are given up on with a notice (Korean here).
    #[test]
    fn grants_that_keep_colliding_are_reported() {
        crate::i18n::set_current(crate::i18n::Lang::from_code("ko").expect("ko registered"));
        let mut a = joined();
        a.session.doc.numbering.nums.push(wordcraft_doc::numbering::Num { id: 5000, ..Default::default() });
        drain_ids(&mut a);
        assert_eq!(a.run("review.newComment", json!({"text": "note"})).unwrap()["pending"], "ids");
        for _ in 0..=LOW_GRANT_RETRIES {
            a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 10, "count": 40 }));
            a.pump_sync();
        }
        let s = status_text(&a);
        crate::i18n::set_current(crate::i18n::Lang::EN);
        assert!(s.contains("이미 쓰고 있습니다"), "{s}");
        assert!(a.session.doc.comments.is_empty());
        assert_eq!(a.session.sync.as_ref().unwrap().ids.available(), 0);
    }

    /// `min-from` (minFrom raised by too much at once) is permanent: no new request, the held command is refused in Korean.
    #[test]
    fn a_min_from_refusal_is_permanent_and_says_so() {
        crate::i18n::set_current(crate::i18n::Lang::from_code("ko").expect("ko registered"));
        let mut a = joined();
        a.run("text.insert", json!({"text": "word"})).unwrap();
        drain_ids(&mut a);
        assert_eq!(a.run("review.newComment", json!({"text": "note"})).unwrap()["pending"], "ids");
        a.host_sync.outbox.clear();
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 0, "count": 0, "error": "min-from too far", "code": "min-from" }));
        a.pump_sync();
        let s = status_text(&a);
        crate::i18n::set_current(crate::i18n::Lang::EN);
        assert!(s.contains("명령 1개를 실행하지 못했습니다") && s.contains("너무 앞서"), "{s}");
        a.pump_sync();
        assert_eq!(lease_requests(&a), 0, "not asked again");
        assert!(a.session.doc.comments.is_empty());
    }

    /// The status lines come out in Korean when the interface language is Korean.
    #[test]
    fn status_lines_follow_the_interface_language() {
        crate::i18n::set_current(crate::i18n::Lang::from_code("ko").expect("ko registered"));
        let mut a = joined();
        a.run("text.insert", json!({"text": "word"})).unwrap();
        drain_ids(&mut a);
        assert_eq!(a.run("review.newComment", json!({"text": "note"})).unwrap()["pending"], "ids");
        assert!(status_text(&a).contains("기다리는 중"), "{}", status_text(&a));
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 0, "count": 0, "error": "x", "code": "user-cap" }));
        a.pump_sync();
        let s = status_text(&a);
        crate::i18n::set_current(crate::i18n::Lang::EN);
        assert!(s.contains("명령 1개를 실행하지 못했습니다") && s.contains("배정된 번호"), "{s}");
    }

    /// The saved bytes hold what the server confirmed, not my unconfirmed edits, and name that revision, even
    /// when a `collab-apply` arrives between the request and the answer.
    #[test]
    fn snapshots_hold_only_confirmed_edits() {
        let mut a = joined();
        let text = |a: &WordApp| a.session.doc.body.iter().filter_map(|b| b.as_para().map(|p| p.text.clone())).collect::<String>();
        a.run("text.insert", json!({"text": "mine"})).unwrap();
        a.pump_sync();
        let sent = a.host_sync.outbox.iter().find(|m| m["type"] == "wordcraft:collab-changed").cloned().expect("sent");
        // Not confirmed yet: the snapshot is the empty confirmed document at rev 0.
        let (_, bytes0, _, rev0) = a.sync_snapshot().unwrap().unwrap();
        assert_eq!(rev0, 0);
        // The server confirms my change as rev 1, then somebody's empty change as rev 2 arrives.
        let ops = sent["data"]["ops"].clone();
        let own = json!({ "rev": 1, "baseRev": 0, "own": true, "seq": sent["seq"], "data": { "v": 1, "ops": ops } });
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [own], "floor": 0 }));
        a.pump_sync();
        a.run("text.insert", json!({"text": " more"})).unwrap();
        let (name1, bytes1, _, rev1) = a.sync_snapshot().unwrap().unwrap();
        assert_eq!(rev1, 1);
        assert_ne!(bytes0, bytes1, "the confirmed edit is in");
        let d = wordcraft_engine::io::open_bytes(&name1, &bytes1).expect("the snapshot opens");
        let t: String = d.body.iter().filter_map(|b| b.as_para().map(|p| p.text.clone())).collect();
        assert!(t.contains("mine") && !t.contains("more"), "only confirmed text is saved: {t}");
        assert!(text(&a).contains("more"), "my unconfirmed edit stays in the editor");
    }

    /// The server asking for a snapshot isn't the user saving: the unsaved-changes state stays. The
    /// user's save while syncing counts the document as saved.
    #[test]
    fn only_the_users_save_counts_the_document_as_saved() {
        let mut a = joined();
        a.run("text.insert", json!({"text": "mine"})).unwrap();
        a.pump_sync();
        assert!(a.session.dirty, "an edit leaves unsaved changes");
        let (_, _, _, rev) = a.sync_save(true).expect("syncing").expect("a snapshot");
        assert_eq!(rev, 0);
        assert!(a.session.dirty, "a snapshot for the server leaves the unsaved changes");
        a.sync_save(false).expect("syncing").expect("a save");
        assert!(!a.session.dirty, "the user's save counts the document as saved");
    }

    /// The host's snapshot path (save, store with `meta`, a later joiner opens it and starts syncing): the joiner's
    /// parts get the room's ids back, so the room's later edits to a header land on it. An older `meta` with only
    /// `ids` starts syncing as before.
    #[test]
    fn a_joiner_from_the_stored_snapshot_gets_the_rooms_part_ids() {
        let mut a = joined();
        a.run("insert.header", json!({"text": "head"})).unwrap();
        a.run("insert.closeHeader", json!({})).unwrap();
        a.pump_sync();
        let sent = changed(&mut a).pop().expect("the header goes out");
        a.host_sync.inbox.push_back(entry(1, &sent, true));
        a.pump_sync();
        let (name, bytes, meta, rev) = a.sync_snapshot().unwrap().unwrap();
        assert_eq!(rev, 1);
        let open = |meta: Value| {
            let doc = wordcraft_engine::io::open_bytes(&name, &bytes).expect("opens");
            let mut b = WordApp::new(wordcraft_engine::Session::new(doc), crate::Services::default());
            b.host_opened = true;
            b.host_sync.inbox.push_back(json!({ "type": "open", "sync": true }));
            b.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-sync-state", "rev": rev, "reset": false, "floor": rev, "meta": meta }));
            b.pump_sync();
            b
        };
        let keys = |x: &WordApp| x.session.doc.parts.keys().copied().collect::<Vec<_>>();
        let b = open(meta.clone());
        assert!(b.session.sync.is_some());
        assert_eq!(keys(&b), keys(&a), "the joiner's part ids are the room's");
        let state = |x: &WordApp| x.session.sync.as_ref().unwrap().confirmed_state().reg.0.clone();
        assert_eq!(state(&b), state(&a));
        let older = open(json!({ "ids": meta["ids"] }));
        assert!(older.session.sync.is_some(), "an older meta still starts syncing");
    }

    /// `local`: the document as shown, my unconfirmed edit in, and nothing marked saved. Asking
    /// for both a snapshot and the local document is refused.
    #[test]
    fn a_local_save_holds_my_unconfirmed_edit_and_marks_nothing_saved() {
        assert_eq!(HostSave::from_flags(false, false), Ok(HostSave::User));
        assert_eq!(HostSave::from_flags(true, false), Ok(HostSave::Snapshot));
        assert_eq!(HostSave::from_flags(false, true), Ok(HostSave::Local));
        assert_eq!(HostSave::from_flags(true, true), Err("invalid-argument"));
        let mut a = joined();
        a.run("text.insert", json!({"text": "mine"})).unwrap();
        a.pump_sync();
        let opened = |name: &str, bytes: &[u8]| {
            let d = wordcraft_engine::io::open_bytes(name, bytes).expect("opens");
            d.body.iter().filter_map(|b| b.as_para().map(|p| p.text.clone())).collect::<String>()
        };
        let (name, bytes) = a.snapshot_bytes().expect("the local document");
        assert!(opened(&name, &bytes).contains("mine"), "my unconfirmed edit is in");
        assert!(a.session.dirty, "nothing is marked saved");
        let (name, bytes, _, _) = a.sync_snapshot().unwrap().unwrap();
        assert!(!opened(&name, &bytes).contains("mine"), "the server's copy leaves it out");
    }

    /// Another document opened in the same page (W2): the first one's unconfirmed edits stay with it and
    /// never land on the new one, whether a non-synced document was opened in between or not.
    #[test]
    fn a_new_document_does_not_take_over_the_last_ones_edits() {
        for between in [false, true] {
            let mut a = joined();
            a.run("text.insert", json!({"text": "AAA"})).unwrap();
            a.pump_sync();
            a.host_sync.outbox.clear();
            if between {
                a.session.set_document(wordcraft_doc::Document::new());
                a.host_sync.inbox.push_back(json!({ "type": "open", "sync": false }));
                a.pump_sync();
            }
            a.session.set_document(wordcraft_doc::Document::new());
            a.host_sync.inbox.push_back(json!({ "type": "open", "sync": true }));
            a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-sync-state", "rev": 7, "reset": false, "floor": 7 }));
            a.pump_sync();
            assert!(!body_text(&a).contains("AAA"), "between={between}: {}", body_text(&a));
            let sync = a.session.sync.as_ref().expect("the new document syncs");
            assert!(!sync.has_pending(), "between={between}: nothing of the old document is waiting to go out");
            assert_eq!(sync.rev(), 7);
            assert!(changed(&mut a).is_empty());
        }
    }

    /// A resync reload whose reset state is handled after the document was replaced (the reset comes first in the
    /// queue, the open marker after it): the edits are laid back, and the page keeps sending.
    #[test]
    fn a_reset_handled_before_its_open_marker_keeps_sending() {
        let mut a = joined();
        a.run("text.insert", json!({"text": "mine"})).unwrap();
        a.pump_sync();
        a.host_sync.outbox.clear();
        a.session.set_document(wordcraft_doc::Document::new());
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-sync-state", "rev": 3, "reset": true, "floor": 3 }));
        a.host_sync.inbox.push_back(json!({ "type": "open", "sync": true }));
        a.pump_sync();
        assert!(body_text(&a).contains("mine"), "{}", body_text(&a));
        assert!(!changed(&mut a).is_empty(), "the laid-back edit goes out");
        a.run("text.insert", json!({"text": " more"})).unwrap();
        a.pump_sync();
        assert!(a.host_sync.ready, "still ready after the open marker");
    }

    /// An edit that no longer fits the sync state (W3) asks the host for a resync instead of failing every edit from
    /// then on; the reload's reset starts syncing again.
    #[test]
    fn an_edit_out_of_step_with_the_state_asks_for_a_resync() {
        let mut a = joined();
        a.host_sync.outbox.clear();
        // A table only the engine's document has: the next edit cannot be turned into ops.
        let mut s = wordcraft_engine::Session::new(wordcraft_doc::Document::new());
        s.run("insert.table", &json!({"rows": 1, "cols": 1})).unwrap();
        let table = s.doc.body.iter().find(|b| !matches!(&***b, wordcraft_doc::Block::Para(_))).unwrap().clone();
        a.session.doc.body.push(table);
        assert!(a.run("text.insert", json!({"text": "x"})).is_err());
        a.pump_sync();
        assert_eq!(resyncs(&a), 1, "{:?}", a.host_sync.outbox);
        a.host_sync.outbox.clear();
        a.session.set_document(wordcraft_doc::Document::new());
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-sync-state", "rev": 4, "reset": true, "floor": 4 }));
        a.host_sync.inbox.push_back(json!({ "type": "open", "sync": true }));
        a.pump_sync();
        a.run("text.insert", json!({"text": "again"})).unwrap();
        a.pump_sync();
        assert!(!changed(&mut a).is_empty(), "syncing again after the reload");
    }

    /// Syncing that cannot go on tells the host (a resync), which reloads the document rather than keep sending
    /// changes the page drops.
    #[test]
    fn stopped_syncing_tells_the_host() {
        let mut a = joined();
        a.host_sync.outbox.clear();
        a.sync_failed("test");
        assert!(a.session.sync.is_none());
        assert_eq!(resyncs(&a), 1);
    }

    /// Opened for simultaneous editing but not connected yet (no sync state): edits wait, and say so (W4). A resync
    /// does not stop typing; the sync state that arrives lets editing start.
    #[test]
    fn edits_wait_for_the_first_sync_state() {
        let mut x = WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default());
        x.host_opened = true;
        x.host_sync.inbox.push_back(json!({ "type": "open", "sync": true }));
        x.pump_sync();
        assert!(x.run("text.insert", json!({"text": "early"})).is_err());
        assert!(!body_text(&x).contains("early"));
        assert!(!status_text(&x).is_empty());
        x.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-sync-state", "rev": 0, "reset": false, "floor": 0 }));
        x.pump_sync();
        x.run("text.insert", json!({"text": "late"})).unwrap();
        assert!(body_text(&x).contains("late"));
        // A document opened without sync is never held.
        let mut y = WordApp::new(wordcraft_engine::Session::new(wordcraft_doc::Document::new()), crate::Services::default());
        y.host_opened = true;
        y.host_sync.inbox.push_back(json!({ "type": "open", "sync": false }));
        y.pump_sync();
        y.run("text.insert", json!({"text": "plain"})).unwrap();
    }

    /// A bundle refused as `invalid` or `limit` (S6) is not answered by a resync that would send the same bundle
    /// again: after a pause it goes out in bundles half the size, and only a single op refused again resyncs.
    /// A refusal naming a bundle no longer in flight is ignored.
    #[test]
    fn a_refused_bundle_goes_again_in_smaller_bundles() {
        let mut a = joined();
        for w in ["one ", "two ", "three ", "four "] {
            a.run("text.insert", json!({"text": w})).unwrap();
            a.run("caret.docStart", json!({})).unwrap();
        }
        a.pump_sync();
        let mut sent = changed(&mut a).pop().expect("sent");
        let total = sent["data"]["ops"].as_array().unwrap().len();
        assert!(total >= 4, "{sent}");
        let reject = |m: &Value, reason: &str| json!({ "type": "wordcraft:collab-reject", "seq": m["seq"], "region": "doc", "reason": reason });
        let mut sizes = vec![];
        // Halved from the size of the refused bundle, not from the most a bundle may hold: one op alone within log2 of it.
        let most = total.ilog2() as usize + 1;
        for round in 0.. {
            assert!(round <= most, "never resynced: {sizes:?}");
            a.host_sync.inbox.push_back(reject(&sent, if round % 2 == 0 { "invalid" } else { "limit" }));
            a.pump_sync();
            if resyncs(&a) > 0 {
                break;
            }
            assert!(changed(&mut a).is_empty(), "not at once");
            // A late refusal for the same bundle changes nothing.
            a.host_sync.inbox.push_back(reject(&sent, "invalid"));
            a.host_sync.hold_until = Some(0.0);
            a.pump_sync();
            assert_eq!(resyncs(&a), 0);
            sent = changed(&mut a).pop().expect("sent again after the pause");
            sizes.push(sent["data"]["ops"].as_array().unwrap().len());
        }
        assert!(sizes.windows(2).all(|w| w[1] <= w[0]), "{sizes:?}");
        assert!(sizes[0] <= total / 2, "{total} -> {sizes:?}");
        assert_eq!(sizes.last(), Some(&1), "{sizes:?}");
        assert!(body_text(&a).contains("four"), "the edits stay for the reset");
    }

    /// My bundle ordered by the server lets bundles grow back to full size.
    #[test]
    fn an_ordered_bundle_restores_the_full_bundle_size() {
        let mut a = joined();
        for w in ["one ", "two "] {
            a.run("text.insert", json!({"text": w})).unwrap();
            a.run("caret.docStart", json!({})).unwrap();
        }
        a.pump_sync();
        let m = changed(&mut a).pop().unwrap();
        let n = m["data"]["ops"].as_array().unwrap().len();
        a.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-reject", "seq": m["seq"], "region": "doc", "reason": "limit" }));
        a.pump_sync();
        assert_eq!(a.host_sync.ops_cap, Some(n / 2));
        a.host_sync.hold_until = Some(0.0);
        a.pump_sync();
        let m = changed(&mut a).pop().unwrap();
        a.host_sync.inbox.push_back(entry(1, &m, true));
        a.pump_sync();
        assert_eq!(a.host_sync.ops_cap, None);
    }

    /// Status lines about simultaneous editing are short, in the interface's language, and name commands as the menus
    /// do: no engine details, no command ids (S2).
    #[test]
    fn sync_status_lines_are_short_and_translated() {
        let hangul = |s: &str| s.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        // An edit out of step with the state.
        let mut a = joined();
        let mut s = wordcraft_engine::Session::new(wordcraft_doc::Document::new());
        s.run("insert.table", &json!({"rows": 1, "cols": 1})).unwrap();
        let table = s.doc.body.iter().find(|b| !matches!(&***b, wordcraft_doc::Block::Para(_))).unwrap().clone();
        a.session.doc.body.push(table);
        assert!(a.run("text.insert", json!({"text": "x"})).is_err());
        let st = status_text(&a);
        assert!(!hangul(&st) && !st.contains("text.insert") && !st.contains("table"), "{st}");
        // A command refused for lack of ids names the command as the ribbon does.
        let mut a = joined();
        a.run("text.insert", json!({"text": "word"})).unwrap();
        drain_ids(&mut a);
        a.host_sync.lease_denied = Some("no more".into());
        let _ = a.run("review.newComment", json!({"text": "note"}));
        let st = status_text(&a);
        assert!(!st.contains("review.newComment") && st.contains("Comment"), "{st}");
        // Edits lost on a reset are named for the resync, not for being offline.
        crate::i18n::set_current(crate::i18n::Lang::from_code("ko").expect("ko registered"));
        let ko = crate::i18n::fmt(tl!("{lost} edit(s) could not be kept while catching up with the server."), &[("lost", "2")]);
        crate::i18n::set_current(crate::i18n::Lang::EN);
        assert!(ko.contains("다시 맞추는"), "{ko}");
    }

    /// Bob's edits reach Alice as the server orders them (`rev`), with Bob's lease for new ids.
    fn relay(from: &mut WordApp, to: &mut WordApp, rev: &mut u64) {
        from.pump_sync();
        for sent in changed(from) {
            *rev += 1;
            let change = |own: bool| json!({ "rev": *rev, "baseRev": sent["baseRev"], "own": own, "seq": sent["seq"], "data": sent["data"] });
            from.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [change(true)], "floor": 0 }));
            to.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-apply", "changes": [change(false)], "floor": 0 }));
            from.pump_sync();
            to.pump_sync();
        }
    }

    /// Bob's place as Alice gets it from the host (`collab-cursors`), from what Bob's page reported.
    fn place_of(bob: &mut WordApp) -> Value {
        let sent = std::rc::Rc::new(std::cell::RefCell::new(None));
        let keep = sent.clone();
        bob.services.on_cursor = Some(Box::new(move |pos| {
            *keep.borrow_mut() = pos.cloned();
            true
        }));
        bob.cursor_sent = None;
        bob.report_cursor();
        bob.services.on_cursor = None;
        let pos = sent.borrow_mut().take().expect("bob reports a place");
        json!({ "cursors": [{ "conn": 2, "user": "bob", "name": "Bob", "color": "#cc0000", "region": "doc", "pos": pos }] })
    }

    /// Bob's place reflects his own edit already: when it reaches Alice before the edit does (places go straight
    /// through the host, changes wait for the server's order), the edit must not move it a second time. Typed at
    /// the end of a line, a second move put it at the start of the next line until Bob moved again.
    #[test]
    fn a_place_that_overtakes_its_own_edit_is_not_moved_twice() {
        let (mut bob, mut alice) = (joined(), joined());
        alice.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 100_000, "count": 4096 }));
        alice.pump_sync();
        let mut rev = 0;
        bob.run("text.insert", json!({"text": "ab"})).unwrap();
        bob.run("text.newParagraph", json!({})).unwrap();
        bob.run("text.insert", json!({"text": "cd"})).unwrap();
        relay(&mut bob, &mut alice, &mut rev);
        for (at, want) in [(2, 3), (1, 2)] {
            // Bob clicks into the first line and types X; his place goes out before the edit is confirmed.
            let mut p = bob.session.doc.start_of(wordcraft_doc::StoryRef::Body);
            p.off = at;
            bob.session.sel = wordcraft_engine::Selection::caret(p);
            bob.run("text.insert", json!({"text": "X"})).unwrap();
            alice.remote_cursors = crate::remote_cursors::parse(&place_of(&mut bob));
            relay(&mut bob, &mut alice, &mut rev);
            let head = &alice.remote_cursors[0].head;
            assert_eq!((head.path.clone(), head.off), (bob.session.sel.focus.path.clone(), want), "typed at {at}");
            assert_eq!(bob.session.sel.focus.off, want);
        }
        // Once Bob's edit is confirmed he says where he is again (nothing waits now), and that place moves with
        // the edits that come after it.
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = seen.clone();
        bob.services.on_cursor = Some(Box::new(move |p| {
            log.borrow_mut().push(p.cloned());
            true
        }));
        bob.run("text.insert", json!({"text": "Y"})).unwrap();
        bob.report_cursor();
        bob.report_cursor();
        relay(&mut bob, &mut alice, &mut rev);
        bob.report_cursor();
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2, "once while the edit waits, once when it is confirmed: {seen:?}");
        assert_eq!((seen[0].as_ref().unwrap()["ahead"].clone(), seen[1].as_ref().unwrap()["ahead"].clone()), (json!(true), json!(false)));
        assert_eq!(seen[1].as_ref().unwrap()["rev"], json!(rev));
        alice.remote_cursors = crate::remote_cursors::parse(&json!({ "cursors": [{ "conn": 2, "region": "doc", "pos": seen[1].clone().unwrap() }] }));
        let off = alice.remote_cursors[0].head.off;
        bob.services.on_cursor = None;
        let mut p = bob.session.doc.start_of(wordcraft_doc::StoryRef::Body);
        p.off = 0;
        bob.session.sel = wordcraft_engine::Selection::caret(p);
        bob.run("text.insert", json!({"text": "Z"})).unwrap();
        relay(&mut bob, &mut alice, &mut rev);
        assert_eq!(alice.remote_cursors[0].head.off, off + 1, "a later edit before the place moves it");
    }

    /// The host sends everyone's place again when one person moves (or someone joins or leaves): Bob's unchanged place
    /// keeps where Carol's edit since moved it on Alice's page, instead of going back to where Bob sent it.
    #[test]
    fn a_place_sent_again_unchanged_keeps_where_edits_moved_it() {
        let (mut bob, mut alice, mut carol) = (joined(), joined(), joined());
        for (x, from) in [(&mut alice, 100_000), (&mut carol, 200_000)] {
            x.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": from, "count": 4096 }));
            x.pump_sync();
        }
        let mut rev = 0;
        // What one page sends reaches the other two in the server's order.
        let mut relay3 = |from: &mut WordApp, mut to: [&mut WordApp; 2]| {
            from.pump_sync();
            for sent in changed(from) {
                rev += 1;
                let change = |own: bool| json!({ "type": "wordcraft:collab-apply", "changes": [{ "rev": rev, "baseRev": sent["baseRev"], "own": own, "seq": sent["seq"], "data": sent["data"] }], "floor": 0 });
                from.host_sync.inbox.push_back(change(true));
                from.pump_sync();
                for x in to.iter_mut() {
                    x.host_sync.inbox.push_back(change(false));
                    x.pump_sync();
                }
            }
        };
        bob.run("text.insert", json!({"text": "abcd"})).unwrap();
        relay3(&mut bob, [&mut alice, &mut carol]);
        let bob_at = place_of(&mut bob);
        assert_eq!(bob_at["cursors"][0]["pos"]["ahead"], json!(false));
        let at = |off: usize| wordcraft_doc::Pos::body(0, off);
        let list = |carol_off: usize| {
            let mut m = bob_at.clone();
            m["cursors"].as_array_mut().unwrap().push(json!({ "conn": 3, "user": "carol", "region": "doc", "pos": crate::remote_cursors::pos_json(&at(carol_off), &at(carol_off), None) }));
            m
        };
        crate::remote_cursors::update(&mut alice.remote_cursors, &list(0));
        assert_eq!(alice.remote_cursors[0].head.off, 4);
        // Carol types before Bob's place; Alice moves it.
        let mut p = carol.session.doc.start_of(wordcraft_doc::StoryRef::Body);
        p.off = 0;
        carol.session.sel = wordcraft_engine::Selection::caret(p);
        carol.run("text.insert", json!({"text": "XY"})).unwrap();
        relay3(&mut carol, [&mut alice, &mut bob]);
        assert_eq!(alice.remote_cursors[0].head.off, 6);
        // Carol moves: the host sends both places again, Bob's as he sent it.
        crate::remote_cursors::update(&mut alice.remote_cursors, &list(2));
        assert_eq!(alice.remote_cursors[0].head.off, 6, "Bob's place stays where Carol's edit took it");
        assert_eq!(alice.remote_cursors[1].head.off, 2);
        // Carol leaves (presence): the list comes again with Bob alone, his place still as he sent it.
        crate::remote_cursors::update(&mut alice.remote_cursors, &bob_at);
        assert_eq!((alice.remote_cursors.len(), alice.remote_cursors[0].head.off), (1, 6), "and when the people change");
        // A new place from Bob is taken as it comes.
        let mut p = bob.session.doc.start_of(wordcraft_doc::StoryRef::Body);
        p.off = 1;
        bob.session.sel = wordcraft_engine::Selection::caret(p);
        crate::remote_cursors::update(&mut alice.remote_cursors, &place_of(&mut bob));
        assert_eq!(alice.remote_cursors[0].head.off, 1);
    }

    /// A reply being written goes with its thread when someone else deletes it, and the writer is told once; a
    /// blank one, or one whose comment the writer deleted, goes quietly.
    #[test]
    fn a_reply_draft_goes_with_its_deleted_thread() {
        let (mut bob, mut alice) = (joined(), joined());
        alice.host_sync.inbox.push_back(json!({ "type": "wordcraft:collab-ids", "from": 100_000, "count": 4096 }));
        alice.pump_sync();
        let mut rev = 0;
        let notice = "Someone else deleted the comment, so the reply you were writing could not be saved.";
        let new = |bob: &mut WordApp| bob.run("review.newComment", json!({"text": "note"})).unwrap()["id"].as_u64().unwrap() as u32;
        let (one, two) = (new(&mut bob), new(&mut bob));
        relay(&mut bob, &mut alice, &mut rev);
        assert!(alice.session.doc.comments.contains_key(&one) && alice.session.doc.comments.contains_key(&two));
        crate::panes::reply_drafts(&mut alice).insert(one, "my answer".into());
        crate::panes::reply_drafts(&mut alice).insert(two, "  ".into());
        bob.run("review.deleteComment", json!({"id": one})).unwrap();
        bob.run("review.deleteComment", json!({"id": two})).unwrap();
        alice.status_msg = None;
        relay(&mut bob, &mut alice, &mut rev);
        assert!(crate::panes::reply_drafts(&mut alice).is_empty(), "both drafts went with their threads");
        assert_eq!(status_text(&alice), notice, "told once, for the one with text");
        // A comment Alice deletes herself takes her draft quietly, also when her deletion comes back confirmed.
        let three = new(&mut bob);
        relay(&mut bob, &mut alice, &mut rev);
        crate::panes::reply_drafts(&mut alice).insert(three, "never mind".into());
        alice.run("review.deleteComment", json!({"id": three})).unwrap();
        alice.status_msg = None;
        relay(&mut alice, &mut bob, &mut rev);
        assert!(crate::panes::reply_drafts(&mut alice).is_empty());
        assert_ne!(status_text(&alice), notice);
        assert!(!bob.session.doc.comments.contains_key(&three));
    }
}
