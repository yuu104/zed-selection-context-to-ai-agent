//! The router's decisions, with no sockets in sight.
//!
//! Everything the router does is a pure function of its tables plus the message
//! that just arrived, so it is all testable: discovery fan-out, first-yes-wins,
//! request-id rewriting, timeouts, disconnects.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::codex::protocol;

/// What the socket layer should do with a decision.
#[derive(Debug, PartialEq)]
pub enum Action {
    Send { conn: u64, message: Value },
    /// This connection registered, so it may now sit idle indefinitely.
    Registered { conn: u64 },
}

impl Action {
    fn send(conn: u64, message: Value) -> Self {
        Self::Send { conn, message }
    }
}

struct Client {
    id: String,
    client_type: String,
}

/// A discovery question we are waiting on.
struct Pending {
    request_id: String,
    source: u64,
    target: u64,
    request: Value,
    deadline: Instant,
}

/// A request we forwarded and owe an answer for.
struct Forwarded {
    source: u64,
    /// Who owes us the answer, so we can speak for them if they vanish.
    target: u64,
    /// The id the caller used. The one we forwarded under is ours, so two
    /// clients cannot collide by both picking `"1"`.
    original_request_id: String,
    deadline: Instant,
}

pub struct Table {
    clients: HashMap<u64, Client>,
    discovery: HashMap<String, Pending>,
    inflight: HashMap<String, Forwarded>,
    /// `(source, request id)` pairs already handed to a client, so a second
    /// "yes" is dropped instead of forwarding the same work twice.
    routed: HashSet<(u64, String)>,
    new_id: Box<dyn Fn() -> String + Send>,
    discovery_timeout: Duration,
    request_timeout: Duration,
}

impl Table {
    pub fn new(
        new_id: Box<dyn Fn() -> String + Send>,
        discovery_timeout: Duration,
        request_timeout: Duration,
    ) -> Self {
        Self {
            clients: HashMap::new(),
            discovery: HashMap::new(),
            inflight: HashMap::new(),
            routed: HashSet::new(),
            new_id,
            discovery_timeout,
            request_timeout,
        }
    }

    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Register, or hand back the id this connection already has. Re-issuing
    /// would strand any `targetClientId` the peer had remembered.
    pub fn register(&mut self, conn: u64, request_id: &str, client_type: &str) -> Vec<Action> {
        if let Some(existing) = self.clients.get(&conn) {
            return vec![
                Action::send(conn, initialize_result(request_id, &existing.id)),
                Action::Registered { conn },
            ];
        }

        let id = (self.new_id)();
        self.clients.insert(
            conn,
            Client {
                id: id.clone(),
                client_type: client_type.to_string(),
            },
        );

        let mut actions = vec![
            Action::send(conn, initialize_result(request_id, &id)),
            Action::Registered { conn },
        ];
        actions.extend(self.announce(conn, &id, client_type, "connected"));
        actions
    }

    /// Ask the other clients who can serve this. A request naming a
    /// `targetClientId` goes only to that client — fanning out would misroute
    /// another editor's traffic once it joins us.
    pub fn request(&mut self, conn: u64, request_id: &str, request: Value, now: Instant) -> Vec<Action> {
        let wanted = request
            .get("targetClientId")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let targets: Vec<u64> = self
            .clients
            .iter()
            .filter(|(key, client)| {
                **key != conn && wanted.as_deref().is_none_or(|id| client.id == id)
            })
            .map(|(key, _)| *key)
            .collect();

        if targets.is_empty() {
            let error = if wanted.is_some() {
                "client-not-found"
            } else {
                "no-client-found"
            };
            return vec![Action::send(
                conn,
                protocol::error_response(request_id, error),
            )];
        }

        let deadline = now + self.discovery_timeout;
        targets
            .into_iter()
            .map(|target| {
                let discovery_id = (self.new_id)();
                self.discovery.insert(
                    discovery_id.clone(),
                    Pending {
                        request_id: request_id.to_string(),
                        source: conn,
                        target,
                        request: request.clone(),
                        deadline,
                    },
                );
                Action::send(
                    target,
                    protocol::discovery_request(&discovery_id, &request),
                )
            })
            .collect()
    }

    /// The first client to say yes gets the request; later answers are dropped.
    pub fn discovery_answer(
        &mut self,
        discovery_id: &str,
        can_handle: bool,
        now: Instant,
    ) -> Vec<Action> {
        let Some(pending) = self.discovery.remove(discovery_id) else {
            return Vec::new();
        };
        let key = (pending.source, pending.request_id.clone());

        if !can_handle {
            // Only give up once nobody is left to ask.
            let outstanding = self
                .discovery
                .values()
                .any(|d| d.source == key.0 && d.request_id == key.1);
            if outstanding || self.routed.contains(&key) {
                return Vec::new();
            }
            return vec![Action::send(
                pending.source,
                protocol::error_response(&pending.request_id, "no-client-found"),
            )];
        }

        if !self.routed.insert(key) {
            return Vec::new();
        }

        // Honour the caller's patience, but never wait longer than our own cap.
        let budget = pending.request["timeoutMs"]
            .as_u64()
            .map(Duration::from_millis)
            .unwrap_or(self.request_timeout)
            .min(self.request_timeout);

        let forward_id = (self.new_id)();
        self.inflight.insert(
            forward_id.clone(),
            Forwarded {
                source: pending.source,
                target: pending.target,
                original_request_id: pending.request_id,
                deadline: now + budget,
            },
        );

        let mut forwarded = pending.request;
        forwarded["requestId"] = json!(forward_id);
        vec![Action::send(pending.target, forwarded)]
    }

    /// Relay the answer to whoever asked, restoring their own request id.
    pub fn response(&mut self, forward_id: &str, mut message: Value) -> Vec<Action> {
        let Some(pending) = self.inflight.remove(forward_id) else {
            return Vec::new();
        };
        self.routed
            .remove(&(pending.source, pending.original_request_id.clone()));

        message["requestId"] = json!(pending.original_request_id);
        vec![Action::send(pending.source, message)]
    }

    /// Relay to the other clients, stamping the real sender so nobody can
    /// claim to be someone else.
    pub fn broadcast(&mut self, from: u64, mut message: Value) -> Vec<Action> {
        let Some(sender) = self.clients.get(&from) else {
            return Vec::new();
        };
        message["sourceClientId"] = json!(sender.id);

        let wanted: Option<Vec<String>> = message["targetClientIds"].as_array().map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });

        self.clients
            .iter()
            .filter(|(key, client)| {
                **key != from
                    && wanted
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&client.id))
            })
            .map(|(key, _)| Action::send(*key, message.clone()))
            .collect()
    }

    pub fn disconnect(&mut self, conn: u64, now: Instant) -> Vec<Action> {
        let Some(client) = self.clients.remove(&conn) else {
            return Vec::new();
        };
        let mut actions = self.announce(conn, &client.id, &client.client_type, "disconnected");

        // Anything we were waiting on from this connection is now dead. Answer
        // as if it had said no, so the caller is not left hanging.
        let orphaned: Vec<String> = self
            .discovery
            .iter()
            .filter(|(_, d)| d.target == conn || d.source == conn)
            .map(|(id, _)| id.clone())
            .collect();
        for id in orphaned {
            actions.extend(self.discovery_answer(&id, false, now));
        }

        // Requests this connection asked for can never be answered now.
        let abandoned: Vec<String> = self
            .inflight
            .iter()
            .filter(|(_, p)| p.source == conn)
            .map(|(id, _)| id.clone())
            .collect();
        for id in abandoned {
            if let Some(pending) = self.inflight.remove(&id) {
                self.routed
                    .remove(&(pending.source, pending.original_request_id));
            }
        }

        // A client that vanished while holding a request owes an answer, so we
        // give one on its behalf rather than letting the caller wait it out.
        let stranded: Vec<String> = self
            .inflight
            .iter()
            .filter(|(_, p)| p.target == conn)
            .map(|(id, _)| id.clone())
            .collect();
        for id in stranded {
            if let Some(pending) = self.inflight.remove(&id) {
                self.routed
                    .remove(&(pending.source, pending.original_request_id.clone()));
                actions.push(Action::send(
                    pending.source,
                    protocol::error_response(
                        &pending.original_request_id,
                        "client-disconnected",
                    ),
                ));
            }
        }

        actions
    }

    /// Fail whatever has run out of time, so nothing waits forever.
    pub fn expire(&mut self, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();

        let expired: Vec<String> = self
            .discovery
            .iter()
            .filter(|(_, d)| d.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            // A silent client counts as a no.
            actions.extend(self.discovery_answer(&id, false, now));
        }

        let timed_out: Vec<String> = self
            .inflight
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in timed_out {
            if let Some(pending) = self.inflight.remove(&id) {
                self.routed
                    .remove(&(pending.source, pending.original_request_id.clone()));
                actions.push(Action::send(
                    pending.source,
                    protocol::error_response(&pending.original_request_id, "request-timeout"),
                ));
            }
        }

        actions
    }

    fn announce(&self, conn: u64, id: &str, client_type: &str, status: &str) -> Vec<Action> {
        let message = json!({
            "type": "broadcast",
            "method": "client-status-changed",
            "sourceClientId": id,
            "version": 0,
            "params": { "clientId": id, "clientType": client_type, "status": status },
        });
        self.clients
            .keys()
            .filter(|key| **key != conn)
            .map(|key| Action::send(*key, message.clone()))
            .collect()
    }
}

fn initialize_result(request_id: &str, client_id: &str) -> Value {
    json!({
        "type": "response",
        "requestId": request_id,
        "resultType": "success",
        "method": "initialize",
        "handledByClientId": client_id,
        "result": { "clientId": client_id },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    const DISCOVERY: Duration = Duration::from_secs(2);
    const REQUEST: Duration = Duration::from_secs(30);

    /// Predictable ids: id-1, id-2, ...
    fn table() -> Table {
        let counter = Arc::new(AtomicU64::new(0));
        Table::new(
            Box::new(move || format!("id-{}", counter.fetch_add(1, Ordering::Relaxed) + 1)),
            DISCOVERY,
            REQUEST,
        )
    }

    fn now() -> Instant {
        Instant::now()
    }

    fn ide_request(request_id: &str) -> Value {
        json!({
            "type": "request",
            "requestId": request_id,
            "sourceClientId": "codex-tui",
            "method": protocol::IDE_CONTEXT,
            "params": { "workspaceRoot": "/work/project" },
        })
    }

    fn sent_to(actions: &[Action], conn: u64) -> Vec<&Value> {
        actions
            .iter()
            .filter_map(|action| match action {
                Action::Send { conn: c, message } if *c == conn => Some(message),
                _ => None,
            })
            .collect()
    }

    fn only_message(actions: &[Action]) -> &Value {
        let sends: Vec<&Value> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Send { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(sends.len(), 1, "expected one message, got {sends:?}");
        sends[0]
    }

    /// Two clients: the CLI on conn 1 and our provider on conn 2.
    fn with_two_clients() -> Table {
        let mut table = table();
        table.register(1, "init-a", "codex-tui");
        table.register(2, "init-b", "zed");
        table
    }

    #[test]
    fn registration_hands_out_an_id_and_frees_the_idle_timeout() {
        let mut table = table();
        let actions = table.register(7, "init-1", "zed");

        let response = sent_to(&actions, 7);
        assert_eq!(response[0]["result"]["clientId"], "id-1");
        assert_eq!(response[0]["requestId"], "init-1");
        assert!(actions.contains(&Action::Registered { conn: 7 }));
        assert_eq!(table.client_count(), 1);
    }

    /// Re-issuing an id would strand any `targetClientId` the peer remembered.
    #[test]
    fn re_registration_returns_the_same_id() {
        let mut table = table();
        table.register(7, "init-1", "zed");
        let again = table.register(7, "init-2", "zed");

        assert_eq!(only_message(&again)["result"]["clientId"], "id-1");
        assert_eq!(table.client_count(), 1);
    }

    #[test]
    fn peers_are_told_when_a_client_arrives_and_leaves() {
        let mut table = table();
        table.register(1, "init-a", "codex-tui");

        let joined = table.register(2, "init-b", "zed");
        let told = sent_to(&joined, 1);
        assert_eq!(told.len(), 1, "the first client was not told");
        assert_eq!(told[0]["method"], "client-status-changed");
        assert_eq!(told[0]["params"]["status"], "connected");
        assert_eq!(told[0]["params"]["clientType"], "zed");

        let left = table.disconnect(2, now());
        let told = sent_to(&left, 1);
        assert_eq!(told[0]["params"]["status"], "disconnected");
    }

    #[test]
    fn a_lone_client_is_told_nobody_can_help() {
        let mut table = table();
        table.register(1, "init-a", "codex-tui");

        let actions = table.request(1, "r1", ide_request("r1"), now());
        let message = only_message(&actions);
        assert_eq!(message["error"], "no-client-found");
        assert_eq!(message["requestId"], "r1");
    }

    #[test]
    fn a_request_is_offered_to_every_other_client() {
        let mut table = with_two_clients();
        let actions = table.request(1, "r1", ide_request("r1"), now());

        let offered = sent_to(&actions, 2);
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0]["type"], "client-discovery-request");
        assert_eq!(offered[0]["request"]["requestId"], "r1");
        assert!(sent_to(&actions, 1).is_empty(), "asked the sender itself");
    }

    #[test]
    fn the_forwarded_request_carries_our_own_id() {
        let mut table = with_two_clients();
        let offered = table.request(1, "r1", ide_request("r1"), now());
        let discovery_id = sent_to(&offered, 2)[0]["requestId"].as_str().unwrap().to_string();

        let forwarded = table.discovery_answer(&discovery_id, true, now());
        let message = only_message(&forwarded);
        assert_eq!(message["method"], protocol::IDE_CONTEXT);
        assert_ne!(
            message["requestId"], "r1",
            "forwarded under the caller's id, so two callers could collide"
        );
    }

    /// Two clients using the same request id must not receive each other's
    /// answers.
    #[test]
    fn colliding_request_ids_do_not_cross_over() {
        let mut table = table();
        table.register(1, "init-a", "cli-one");
        table.register(2, "init-b", "cli-two");
        table.register(3, "init-c", "zed");

        // Both callers pick "1".
        let a = table.request(1, "1", ide_request("1"), now());
        let b = table.request(2, "1", ide_request("1"), now());
        let a_discovery = sent_to(&a, 3)[0]["requestId"].as_str().unwrap().to_string();
        let b_discovery = sent_to(&b, 3)[0]["requestId"].as_str().unwrap().to_string();

        let a_forward = only_message(&table.discovery_answer(&a_discovery, true, now()))["requestId"]
            .as_str()
            .unwrap()
            .to_string();
        let b_forward = only_message(&table.discovery_answer(&b_discovery, true, now()))["requestId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(a_forward, b_forward);

        // Answer the second caller only.
        let relayed = table.response(&b_forward, json!({
            "type": "response", "requestId": b_forward,
            "resultType": "success", "result": { "ideContext": { "who": "b" } },
        }));
        match &relayed[0] {
            Action::Send { conn, message } => {
                assert_eq!(*conn, 2, "the answer went to the wrong caller");
                assert_eq!(message["requestId"], "1", "the caller's own id was lost");
                assert_eq!(message["result"]["ideContext"]["who"], "b");
            }
            other => panic!("unexpected: {other:?}"),
        }

        // The first caller is still waiting, untouched.
        assert!(table.response(&a_forward, json!({ "type": "response" })).len() == 1);
    }

    #[test]
    fn the_first_yes_wins_and_later_ones_are_dropped() {
        let mut table = table();
        table.register(1, "init-a", "codex-tui");
        table.register(2, "init-b", "zed");
        table.register(3, "init-c", "other-editor");

        let offered = table.request(1, "r1", ide_request("r1"), now());
        let first = sent_to(&offered, 2)[0]["requestId"].as_str().unwrap().to_string();
        let second = sent_to(&offered, 3)[0]["requestId"].as_str().unwrap().to_string();

        assert_eq!(table.discovery_answer(&first, true, now()).len(), 1);
        assert!(
            table.discovery_answer(&second, true, now()).is_empty(),
            "the request was forwarded twice"
        );
    }

    #[test]
    fn one_no_is_not_enough_to_give_up() {
        let mut table = table();
        table.register(1, "init-a", "codex-tui");
        table.register(2, "init-b", "zed");
        table.register(3, "init-c", "other-editor");

        let offered = table.request(1, "r1", ide_request("r1"), now());
        let first = sent_to(&offered, 2)[0]["requestId"].as_str().unwrap().to_string();
        let second = sent_to(&offered, 3)[0]["requestId"].as_str().unwrap().to_string();

        assert!(
            table.discovery_answer(&first, false, now()).is_empty(),
            "gave up while another client was still thinking"
        );
        let done = table.discovery_answer(&second, false, now());
        assert_eq!(only_message(&done)["error"], "no-client-found");
    }

    #[test]
    fn an_unknown_target_is_reported_as_such() {
        let mut table = with_two_clients();
        let mut request = ide_request("r1");
        request["targetClientId"] = json!("nobody");

        let actions = table.request(1, "r1", request, now());
        assert_eq!(only_message(&actions)["error"], "client-not-found");
    }

    #[test]
    fn a_named_target_is_the_only_one_asked() {
        let mut table = table();
        table.register(1, "init-a", "codex-tui");
        table.register(2, "init-b", "zed"); // id-2
        table.register(3, "init-c", "other-editor"); // id-3

        let mut request = ide_request("r1");
        request["targetClientId"] = json!("id-3");

        let actions = table.request(1, "r1", request, now());
        assert!(sent_to(&actions, 2).is_empty(), "asked a client it did not name");
        assert_eq!(sent_to(&actions, 3).len(), 1);
    }

    #[test]
    fn a_silent_client_times_out_as_a_no() {
        let mut table = with_two_clients();
        let start = now();
        table.request(1, "r1", ide_request("r1"), start);

        assert!(table.expire(start).is_empty(), "expired too early");
        let actions = table.expire(start + DISCOVERY + Duration::from_millis(1));
        assert_eq!(only_message(&actions)["error"], "no-client-found");
    }

    #[test]
    fn a_client_that_never_answers_hits_the_request_timeout() {
        let mut table = with_two_clients();
        let start = now();
        let offered = table.request(1, "r1", ide_request("r1"), start);
        let discovery_id = sent_to(&offered, 2)[0]["requestId"].as_str().unwrap().to_string();
        table.discovery_answer(&discovery_id, true, start);

        assert!(table.expire(start + Duration::from_secs(1)).is_empty());
        let actions = table.expire(start + REQUEST + Duration::from_millis(1));
        let message = only_message(&actions);
        assert_eq!(message["error"], "request-timeout");
        assert_eq!(message["requestId"], "r1");
    }

    /// A caller that says how long it will wait must not be outlived.
    #[test]
    fn the_callers_own_timeout_is_honoured() {
        let mut table = with_two_clients();
        let start = now();
        let mut request = ide_request("r1");
        request["timeoutMs"] = json!(500);

        let offered = table.request(1, "r1", request, start);
        let discovery_id = sent_to(&offered, 2)[0]["requestId"].as_str().unwrap().to_string();
        table.discovery_answer(&discovery_id, true, start);

        let actions = table.expire(start + Duration::from_millis(501));
        assert_eq!(only_message(&actions)["error"], "request-timeout");
    }

    #[test]
    fn a_broadcast_reaches_the_others_and_names_its_real_sender() {
        let mut table = with_two_clients();
        let actions = table.broadcast(
            1,
            json!({
                "type": "broadcast",
                "method": "query-cache-invalidate",
                "sourceClientId": "pretending-to-be-someone-else",
                "params": {},
            }),
        );

        let seen = sent_to(&actions, 2);
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0]["sourceClientId"], "id-1",
            "a client was allowed to forge its identity"
        );
        assert!(sent_to(&actions, 1).is_empty(), "echoed back to the sender");
    }

    #[test]
    fn a_targeted_broadcast_skips_everyone_else() {
        let mut table = table();
        table.register(1, "init-a", "codex-tui");
        table.register(2, "init-b", "zed"); // id-2
        table.register(3, "init-c", "other"); // id-3

        let actions = table.broadcast(
            1,
            json!({
                "type": "broadcast",
                "method": "something",
                "targetClientIds": ["id-3"],
                "params": {},
            }),
        );
        assert!(sent_to(&actions, 2).is_empty());
        assert_eq!(sent_to(&actions, 3).len(), 1);
    }

    #[test]
    fn a_disconnect_releases_whatever_was_waiting_on_it() {
        let mut table = with_two_clients();
        let start = now();
        table.request(1, "r1", ide_request("r1"), start);

        // The provider goes away before answering the discovery question.
        let actions = table.disconnect(2, start);
        let told = sent_to(&actions, 1);
        assert!(
            told.iter().any(|m| m["error"] == "no-client-found"),
            "the caller was left hanging: {told:?}"
        );
    }

    /// A provider that dies holding a request must not leave the caller waiting
    /// for its own timeout.
    #[test]
    fn a_provider_that_dies_mid_request_is_answered_for() {
        let mut table = with_two_clients();
        let start = now();
        let offered = table.request(1, "r1", ide_request("r1"), start);
        let discovery_id = sent_to(&offered, 2)[0]["requestId"].as_str().unwrap().to_string();
        table.discovery_answer(&discovery_id, true, start);

        let actions = table.disconnect(2, start);
        let told = sent_to(&actions, 1);
        assert!(
            told.iter()
                .any(|m| m["error"] == "client-disconnected" && m["requestId"] == "r1"),
            "the caller was left hanging: {told:?}"
        );
    }

    #[test]
    fn responses_for_unknown_requests_are_ignored() {
        let mut table = with_two_clients();
        assert!(table.response("never-heard-of-it", json!({})).is_empty());
        assert!(table.discovery_answer("nor-this", true, now()).is_empty());
    }
}
