//! Antithesis workload driver for Hyperswitch.
//!
//! A hegel concurrent state machine that drives the v1 REST API of two router
//! replicas (payments, 3DS redirects, cancels, refunds, lists) for two merchants,
//! one in Redis KV storage mode and one Postgres-only, against the mock processor,
//! and checks every response against a model of what it has seen. See
//! antithesis/README.md for the properties.

mod http;
mod model;

use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

use antithesis_instrumentation as _;
use antithesis_sdk::{assert_always, assert_reachable, assert_sometimes, assert_sometimes_greater_than};
use hegel::{generators as gs, TestCase};
use http::{Http, Resp};
use model::{payment_terminal, Card, Create, Outcome, Payment, Refund, State, KV_TTL};
use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};

const ADMIN_KEY: &str = "test_admin";
const ADMIN_AUTH: &str = "admin-api-key=test_admin";
const CONNECTOR: &str = "phonypay";
const MERCHANT_PREFIXES: [(&str, bool); 2] = [("antkv", true), ("antpg", false)];

fn env_list(name: &str, default: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_else(|_| default.to_owned())
        .split(',')
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Records what a rule did: a hegel note, and a log line when DRIVER_TRACE is set (local runs).
fn note(tc: &TestCase, msg: &str) {
    if *TRACE.get_or_init(|| std::env::var("DRIVER_TRACE").is_ok_and(|v| !v.is_empty())) {
        println!("[trace] {msg}");
    }
    tc.note(msg);
}

fn log(msg: impl AsRef<str>) {
    println!("[driver] {}", msg.as_ref());
}

/// An API key the driver created to test revocation.
#[derive(Clone, Debug)]
struct KeyRec {
    merchant: usize,
    key_id: String,
    api_key: String,
    /// When a revoke request was acknowledged.
    revoked_at: Option<Instant>,
}

/// How long after an acknowledged revocation every router must reject the key.
const REVOCATION_GRACE: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
struct Merchant {
    id: String,
    api_key: String,
    kv: bool,
}

struct Workload {
    http: Http,
    slow_http: Http,
    routers: Vec<String>,
    processor: String,
    merchants: Vec<Merchant>,
    state: Mutex<State>,
    keys: Mutex<Vec<KeyRec>>,
    /// Rules hold it shared; the eventually takes it exclusively for a quiet system.
    quiesce: RwLock<()>,
    eventually_started: AtomicBool,
    eventually_after: Option<Duration>,
    eventually_enabled: bool,
    started: Instant,
    rounds: AtomicU64,
}

fn card_json(card: Card) -> Value {
    json!({
        "card": {
            "card_number": card.number(),
            "card_exp_month": "10",
            "card_exp_year": "35",
            "card_holder_name": "Ada Lovelace",
            "card_cvc": "123"
        }
    })
}

impl Workload {
    fn key<'a>(&'a self, m: usize) -> [(&'static str, &'a str); 1] {
        [("api-key", self.merchants[m].api_key.as_str())]
    }

    fn url(&self, router: usize, path: &str) -> String {
        format!("{}{}", self.routers[router], path)
    }

    fn draw_router(&self, tc: &TestCase) -> usize {
        tc.draw(gs::integers::<usize>().min_value(0).max_value(self.routers.len() - 1))
    }

    /// Picks a payment: usually a recent one, so requests on the same payment overlap.
    fn draw_payment(&self, tc: &TestCase, filter: impl Fn(&Payment) -> bool) -> Option<(usize, String)> {
        let candidates: Vec<(usize, String)> = {
            let s = self.state.lock();
            let recent = tc.draw(gs::weighted_booleans(0.75));
            let iter: Box<dyn Iterator<Item = &(usize, String)>> = if recent {
                Box::new(s.order.iter().rev().take(8))
            } else {
                Box::new(s.order.iter())
            };
            iter.filter(|k| s.payments.get(*k).is_some_and(&filter)).cloned().collect()
        };
        if candidates.is_empty() {
            return None;
        }
        let i = tc.draw(gs::integers::<usize>().min_value(0).max_value(candidates.len() - 1));
        Some(candidates[i].clone())
    }

    fn draw_refund(&self, tc: &TestCase) -> Option<(usize, String)> {
        let candidates: Vec<(usize, String)> = {
            let s = self.state.lock();
            let recent = tc.draw(gs::weighted_booleans(0.7));
            if recent {
                s.refund_order.iter().rev().take(8).cloned().collect()
            } else {
                s.refund_order.clone()
            }
        };
        if candidates.is_empty() {
            return None;
        }
        let i = tc.draw(gs::integers::<usize>().min_value(0).max_value(candidates.len() - 1));
        Some(candidates[i].clone())
    }

    /// Records a payment response: status, connector transaction id and field checks.
    fn record_payment_response(
        &self,
        key: &(usize, String),
        body: &Value,
        start: Instant,
        end: Instant,
        source: &'static str,
        router: usize,
    ) {
        let status = body["status"].as_str().unwrap_or("").to_owned();
        model::exploration_status("payment", &status);
        let mut s = self.state.lock();
        s.check_payment_body(key, body, source);
        if let Some(txn) = body["connector_transaction_id"].as_str() {
            if let Some(p) = s.payments.get_mut(key) {
                if let Some(old) = &p.connector_txn_id {
                    assert_always!(
                        old == txn,
                        "a payment's connector transaction id never changes",
                        &json!({"merchant": key.0, "payment_id": key.1, "old": old, "new": txn, "source": source})
                    );
                } else {
                    p.connector_txn_id = Some(txn.to_owned());
                }
            }
        }
        s.observe_payment(key, &status, start, end, source, router);
    }

    fn not_found(resp: &Resp) -> bool {
        matches!(resp, Resp::Client(404, _))
            || resp.error_code().as_deref() == Some("HE_02")
            || resp.error_message().to_lowercase().contains("not found")
            || resp.error_message().to_lowercase().contains("does not exist")
    }

    fn note_unknown(&self, what: &str, resp: &Resp) {
        if resp.unknown() {
            assert_sometimes!(true, "a request's outcome is unknown (5xx or no response)");
            log(format!("{what}: outcome unknown: {}", resp.summary()));
        }
    }

    // ---------------------------------------------------------------- rules

    fn create_payment(&self, tc: &TestCase) {
        let m = tc.draw(gs::integers::<usize>().min_value(0).max_value(self.merchants.len() - 1));
        let router = self.draw_router(tc);
        let card = tc.draw(gs::sampled_from(Card::ALL.to_vec()));
        let confirm = tc.draw(gs::weighted_booleans(0.6));
        let with_pm = confirm || tc.draw(gs::weighted_booleans(0.8));
        // Sometimes reuse an id: a duplicate for the same merchant must be rejected; the
        // same id under the other merchant is a separate payment.
        let reuse = tc.draw(gs::weighted_booleans(0.08));
        let (key, amount) = {
            let mut s = self.state.lock();
            let amount = s.fresh_amount();
            let reused = if reuse && !s.order.is_empty() {
                let i = tc.draw(gs::integers::<usize>().min_value(0).max_value(s.order.len() - 1));
                Some(s.order[i].1.clone())
            } else {
                None
            };
            let id = reused.unwrap_or_else(|| {
                s.next_payment += 1;
                format!("pay_ant_{:06}", s.next_payment)
            });
            let key = (m, id.clone());
            let now = Instant::now();
            let p = s.payments.entry(key.clone()).or_insert_with(|| Payment {
                merchant: m,
                id: id.clone(),
                card,
                creates: vec![],
                updates: vec![],
                created_at: now,
                last_write: now,
                terminal: None,
                last: None,
                connector_txn_id: None,
                refunds: vec![],
                cancel_attempted: false,
                three_ds_attempted: false,
                acked_end: None,
                three_ds_completed: None,
            });
            if !p.creates.is_empty() {
                assert_sometimes!(true, "a payment id is reused for a second create");
            }
            p.creates.push(Create { amount, outcome: Outcome::Unknown });
            let card = p.card;
            if !s.order.contains(&key) {
                s.order.push(key.clone());
            }
            ((key, card), amount)
        };
        let ((m, id), card) = key;
        let key = (m, id.clone());
        let mut body = json!({
            "payment_id": id,
            "amount": amount,
            "currency": "USD",
            "confirm": confirm,
            "capture_method": "automatic",
            "authentication_type": if card == Card::ThreeDs { "three_ds" } else { "no_three_ds" },
            "customer_id": format!("cus_ant_{}", amount % 7),
            "email": "ada@example.com",
            "description": "antithesis",
            "return_url": "https://example.com/return",
        });
        if with_pm {
            body["payment_method"] = json!("card");
            body["payment_method_type"] = json!("credit");
            body["payment_method_data"] = card_json(card);
        }
        let start = Instant::now();
        let resp = self.http.post(&self.url(router, "/payments"), &self.key(m), &body);
        let end = Instant::now();
        note(tc, &format!("create {id} m{m} amount={amount} r{router} {card:?} confirm={confirm} -> {}", resp.summary()));
        let outcome = match &resp {
            Resp::Ok(..) => Outcome::Acked,
            Resp::Client(..) => Outcome::Rejected,
            _ => Outcome::Unknown,
        };
        {
            let mut s = self.state.lock();
            let mut acked_creates = 0;
            if let Some(p) = s.payments.get_mut(&key) {
                if let Some(c) = p.creates.iter_mut().find(|c| c.amount == amount) {
                    c.outcome = outcome;
                }
                if outcome == Outcome::Acked && p.acked_end.is_none() {
                    p.acked_end = Some(end);
                }
                p.last_write = end;
                acked_creates = p.creates.iter().filter(|c| c.outcome == Outcome::Acked).count();
                if outcome == Outcome::Rejected && p.creates.len() > 1 {
                    assert_sometimes!(true, "a duplicate payment create is rejected");
                }
            }
            assert_always!(
                acked_creates <= 1,
                "only one create succeeds per merchant and payment id",
                &json!({"merchant": m, "payment_id": id, "router": router,
                        "creates": s.payments.get(&key).map(|p| p.creates.clone())})
            );
        }
        match &resp {
            Resp::Ok(_, v) => {
                let status = v["status"].as_str().unwrap_or("");
                let expected: &[&str] = match (confirm, with_pm, card) {
                    (false, true, _) => &["requires_confirmation"],
                    (false, false, _) => &["requires_payment_method"],
                    (true, _, Card::Decline) => &["failed"],
                    (true, _, Card::ThreeDs) => &["requires_customer_action"],
                    (true, _, Card::ProcessorError) => &["processing", "failed"],
                    (true, _, _) => &["succeeded"],
                };
                // A processor call can time out, which leaves the payment processing.
                let ok = expected.contains(&status) || (confirm && status == "processing");
                assert_always!(
                    ok,
                    "a created payment has the status its card and request call for",
                    &json!({"merchant": m, "payment_id": id, "status": status, "expected": expected,
                            "card": card, "confirm": confirm, "router": router})
                );
                self.record_payment_response(&key, v, start, end, "create", router);
            }
            Resp::Client(..) => {
                let duplicate = self.state.lock().payments.get(&key).is_some_and(|p| p.creates.len() > 1);
                if !duplicate {
                    log(format!("create {id} rejected: {}", resp.summary()));
                }
                assert_always!(
                    duplicate,
                    "a valid payment create is never rejected",
                    &json!({"merchant": m, "payment_id": id, "router": router, "response": resp.summary()})
                );
            }
            _ => self.note_unknown("create", &resp),
        }
    }

    fn confirm_payment(&self, tc: &TestCase) {
        // Mostly payments waiting for confirmation; sometimes any payment, which must be
        // rejected unless it can still be confirmed.
        let any = tc.draw(gs::weighted_booleans(0.2));
        let Some(key) = self.draw_payment(tc, |p| {
            p.may_exist() && (any || matches!(p.status(), Some("requires_confirmation" | "requires_payment_method") | None))
        }) else {
            return;
        };
        let router = self.draw_router(tc);
        let (card, before) = {
            let s = self.state.lock();
            let p = &s.payments[&key];
            (p.card, p.terminal.clone())
        };
        let body = json!({
            "payment_method": "card",
            "payment_method_type": "credit",
            "payment_method_data": card_json(card),
            "return_url": "https://example.com/return",
        });
        let start = Instant::now();
        let resp = self.http.post(
            &self.url(router, &format!("/payments/{}/confirm", key.1)),
            &self.key(key.0),
            &body,
        );
        let end = Instant::now();
        note(tc, &format!("confirm {} m{} r{router} -> {}", key.1, key.0, resp.summary()));
        {
            let mut s = self.state.lock();
            if let Some(p) = s.payments.get_mut(&key) {
                p.last_write = end;
            }
        }
        match &resp {
            Resp::Ok(_, v) => {
                // Confirming a payment that already reached a terminal status must fail.
                assert_always!(
                    before.is_none(),
                    "a payment in a terminal status is never confirmed again",
                    &json!({"merchant": key.0, "payment_id": key.1,
                            "terminal": before.as_ref().map(|t| &t.status),
                            "response_status": v["status"], "router": router})
                );
                self.record_payment_response(&key, v, start, end, "confirm", router);
            }
            Resp::Client(..) => {
                if before.is_some() {
                    assert_sometimes!(true, "confirming a finished payment is rejected");
                }
            }
            _ => self.note_unknown("confirm", &resp),
        }
    }

    fn retrieve_payment(&self, tc: &TestCase) {
        let Some(key) = self.draw_payment(tc, |p| p.may_exist()) else { return };
        let router = self.draw_router(tc);
        let force_sync = tc.draw(gs::weighted_booleans(0.4));
        let start = Instant::now();
        let resp = self.http.get(
            &self.url(router, &format!("/payments/{}?force_sync={force_sync}", key.1)),
            &self.key(key.0),
        );
        let end = Instant::now();
        note(tc, &format!("retrieve {} m{} r{router} sync={force_sync} -> {}", key.1, key.0, resp.summary()));
        match &resp {
            Resp::Ok(_, v) => {
                self.record_payment_response(&key, v, start, end, "retrieve", router);
                if force_sync {
                    let mut s = self.state.lock();
                    if let Some(p) = s.payments.get_mut(&key) {
                        p.last_write = end;
                    }
                }
            }
            r if Self::not_found(r) => {
                let s = self.state.lock();
                let p = &s.payments[&key];
                // Only a create acknowledged before this read started must be visible to it.
                assert_always!(
                    !p.acked_end.is_some_and(|t| t < start),
                    "an acknowledged payment is never lost",
                    &json!({"merchant": key.0, "payment_id": key.1, "router": router,
                            "creates": p.creates, "age_secs": model::secs(p.created_at),
                            "since_last_write_secs": model::secs(p.last_write),
                            "response": resp.summary()})
                );
            }
            _ => self.note_unknown("retrieve", &resp),
        }
    }

    /// The customer finishes a 3DS challenge, then the browser returns to Hyperswitch.
    fn complete_three_ds(&self, tc: &TestCase) {
        let Some(key) = self.draw_payment(tc, |p| {
            p.status() == Some("requires_customer_action")
                && !p.cancel_attempted
                && !p.three_ds_attempted
                && p.connector_txn_id.is_some()
        }) else {
            return;
        };
        let success = tc.draw(gs::weighted_booleans(0.75));
        let txn = {
            let mut s = self.state.lock();
            let Some(p) = s.payments.get_mut(&key) else { return };
            if p.cancel_attempted || p.three_ds_attempted {
                return;
            }
            p.three_ds_attempted = true;
            p.connector_txn_id.clone().unwrap_or_default()
        };
        let resp = self.http.post(
            &format!("{}/test/complete/{txn}", self.processor),
            &[],
            &json!({"success": success}),
        );
        let Some(completed) = resp.ok().cloned() else {
            // The call may or may not have reached the processor; the eventually only checks
            // payments whose outcome the processor confirmed.
            log(format!("processor complete {txn} failed: {}", resp.summary()));
            return;
        };
        // Record what the processor actually holds (an earlier, timed-out call may have applied).
        let success = match completed["status"].as_str() {
            Some("succeeded") => true,
            Some("failed") => false,
            _ => return,
        };
        if let Some(p) = self.state.lock().payments.get_mut(&key) {
            p.three_ds_completed = Some(success);
        }
        assert_sometimes!(true, "a customer finishes a 3DS challenge");
        let router = self.draw_router(tc);
        let via_redirect = tc.draw(gs::weighted_booleans(0.6));
        // The browser returns to the callback URL the router gave the processor (tokenized in
        // the `enforced` payment_callback mode), on whichever router the load balancer picks.
        let return_path = completed["return_url"]
            .as_str()
            .and_then(|u| u.find("/payments/").map(|i| u[i..].to_owned()));
        if let (true, Some(path)) = (via_redirect, &return_path) {
            let r = self.http.get(&self.url(router, path), &[]);
            note(tc, &format!("redirect {} -> {}", key.1, r.summary()));
            assert_sometimes!(
                matches!(r, Resp::Ok(..) | Resp::Redirect(_)),
                "a customer returns from a 3DS challenge through the redirect endpoint"
            );
        }
        let start = Instant::now();
        let resp = self.http.get(
            &self.url(router, &format!("/payments/{}?force_sync=true", key.1)),
            &self.key(key.0),
        );
        let end = Instant::now();
        note(tc, &format!("3ds sync {} success={success} -> {}", key.1, resp.summary()));
        if let Resp::Ok(_, v) = &resp {
            let status = v["status"].as_str().unwrap_or("");
            let expected = if success { "succeeded" } else { "failed" };
            // A sync that couldn't reach the processor may leave the payment as it was, but it
            // must never show the opposite outcome.
            assert_always!(
                status == expected || status == "requires_customer_action" || status == "processing",
                "a synced 3DS payment never shows the opposite of the processor's outcome",
                &json!({"merchant": key.0, "payment_id": key.1, "status": status,
                        "processor_outcome": expected, "router": router})
            );
            assert_sometimes!(status == expected, "a 3DS payment syncs to the processor's outcome");
            self.record_payment_response(&key, v, start, end, "3ds_sync", router);
        }
    }

    /// Changes the amount of a payment that hasn't been confirmed yet.
    fn update_payment(&self, tc: &TestCase) {
        let Some(key) = self.draw_payment(tc, |p| {
            p.may_exist() && matches!(p.status(), Some("requires_confirmation" | "requires_payment_method"))
        }) else {
            return;
        };
        let router = self.draw_router(tc);
        let (amount, before) = {
            let mut s = self.state.lock();
            let amount = s.fresh_amount();
            let Some(p) = s.payments.get_mut(&key) else { return };
            p.updates.push(Create { amount, outcome: Outcome::Unknown });
            (amount, p.terminal.clone())
        };
        let start = Instant::now();
        let resp = self.http.post(
            &self.url(router, &format!("/payments/{}", key.1)),
            &self.key(key.0),
            &json!({"amount": amount, "description": "antithesis update"}),
        );
        let end = Instant::now();
        note(tc, &format!("update {} m{} amount={amount} r{router} -> {}", key.1, key.0, resp.summary()));
        let outcome = match &resp {
            Resp::Ok(..) => Outcome::Acked,
            Resp::Client(..) => Outcome::Rejected,
            _ => Outcome::Unknown,
        };
        {
            let mut s = self.state.lock();
            if let Some(p) = s.payments.get_mut(&key) {
                if let Some(u) = p.updates.iter_mut().rev().find(|u| u.amount == amount) {
                    u.outcome = outcome;
                }
                p.last_write = end;
            }
        }
        match &resp {
            Resp::Ok(_, v) => {
                assert_always!(
                    before.is_none(),
                    "a payment in a terminal status never has its amount changed",
                    &json!({"merchant": key.0, "payment_id": key.1,
                            "terminal": before.as_ref().map(|t| &t.status), "new_amount": amount})
                );
                assert_sometimes!(true, "a payment's amount is updated before confirmation");
                self.record_payment_response(&key, v, start, end, "update", router);
            }
            Resp::Client(..) => assert_sometimes!(true, "a payment update is rejected"),
            _ => self.note_unknown("update", &resp),
        }
    }

    fn cancel_payment(&self, tc: &TestCase) {
        let Some(key) = self.draw_payment(tc, |p| {
            p.may_exist()
                && !p.three_ds_attempted
                && matches!(p.status(), Some("requires_confirmation" | "requires_payment_method"))
        }) else {
            return;
        };
        {
            let mut s = self.state.lock();
            let Some(p) = s.payments.get_mut(&key) else { return };
            if p.three_ds_attempted {
                return;
            }
            p.cancel_attempted = true;
        }
        let router = self.draw_router(tc);
        let start = Instant::now();
        let resp = self.http.post(
            &self.url(router, &format!("/payments/{}/cancel", key.1)),
            &self.key(key.0),
            &json!({"cancellation_reason": "requested_by_customer"}),
        );
        let end = Instant::now();
        note(tc, &format!("cancel {} m{} r{router} -> {}", key.1, key.0, resp.summary()));
        match &resp {
            Resp::Ok(_, v) => self.record_payment_response(&key, v, start, end, "cancel", router),
            Resp::Client(..) => assert_sometimes!(true, "a cancel is rejected"),
            _ => self.note_unknown("cancel", &resp),
        }
    }

    fn create_refund(&self, tc: &TestCase) {
        let Some(pkey) = self.draw_payment(tc, |p| p.status() == Some("succeeded") && p.amount().is_some())
        else {
            return;
        };
        let router = self.draw_router(tc);
        let reuse = tc.draw(gs::weighted_booleans(0.05));
        let (rkey, amount, payment_amount, since_write, duplicate_id) = {
            let mut s = self.state.lock();
            let p = &s.payments[&pkey];
            let payment_amount = p.amount().unwrap_or(0);
            let since_write = p.last_write.elapsed();
            let existing = p.refunds.clone();
            // Remaining as the driver last saw it; the system knows better.
            let refunded: i64 = existing
                .iter()
                .filter_map(|r| s.refunds.get(&(pkey.0, r.clone())))
                .filter(|r| r.outcome != Outcome::Rejected && r.terminal.as_ref().map(|t| t.status.as_str()) != Some("failed"))
                .map(|r| r.amount)
                .sum();
            let remaining = (payment_amount - refunded).max(1);
            let kind = tc.draw(gs::integers::<u8>().min_value(0).max_value(9));
            let amount = match kind {
                0..=3 => remaining,                                        // the rest
                4..=7 => tc.draw(gs::integers::<i64>().min_value(1).max_value(remaining)), // part of it
                8 => tc.draw(gs::integers::<i64>().min_value(1).max_value(payment_amount / 3 + 1)),
                _ => remaining + tc.draw(gs::integers::<i64>().min_value(1).max_value(500)), // too much
            };
            // Only an id the system acknowledged is a duplicate; a rejected request created nothing.
            let reusable: Vec<String> = existing
                .iter()
                .filter(|r| s.refunds.get(&(pkey.0, (*r).clone())).is_some_and(|r| r.outcome == Outcome::Acked))
                .cloned()
                .collect();
            let id = if reuse && !reusable.is_empty() {
                let i = tc.draw(gs::integers::<usize>().min_value(0).max_value(reusable.len() - 1));
                reusable[i].clone()
            } else {
                s.next_refund += 1;
                format!("ref_ant_{:06}", s.next_refund)
            };
            let rkey = (pkey.0, id.clone());
            if s.refunds.contains_key(&rkey) {
                // Duplicate refund id: the request must be rejected; don't track it as new.
                (rkey, amount, payment_amount, since_write, true)
            } else {
                s.refunds.insert(
                    rkey.clone(),
                    Refund {
                        merchant: pkey.0,
                        id: id.clone(),
                        payment_id: pkey.1.clone(),
                        amount,
                        outcome: Outcome::Unknown,
                        acked_end: None,
                        terminal: None,
                        last: None,
                    },
                );
                s.refund_order.push(rkey.clone());
                if let Some(p) = s.payments.get_mut(&pkey) {
                    p.refunds.push(id.clone());
                }
                (rkey, amount, payment_amount, since_write, false)
            }
        };
        if self.merchants[pkey.0].kv {
            // Steers toward refunds on payments whose Redis entries may have expired.
            assert_sometimes_greater_than!(
                since_write.as_secs(),
                KV_TTL.as_secs(),
                "a KV merchant refunds a payment after its redis entry could have expired",
                &json!({"payment_id": pkey.1})
            );
        }
        let body = json!({
            "payment_id": pkey.1,
            "refund_id": rkey.1,
            "amount": amount,
            "reason": "antithesis",
            "refund_type": "instant",
        });
        let start = Instant::now();
        let resp = self.http.post(&self.url(router, "/refunds"), &self.key(pkey.0), &body);
        let end = Instant::now();
        note(tc, &format!("refund {} on {} amount={amount}/{payment_amount} -> {}", rkey.1, pkey.1, resp.summary()));
        {
            let mut s = self.state.lock();
            if let Some(p) = s.payments.get_mut(&pkey) {
                p.last_write = end;
            }
        }
        if duplicate_id {
            // The original refund's outcome may be unknown, so only a 200 that echoes the
            // new request (not the original refund) is a second refund.
            let original = self.state.lock().refunds.get(&rkey).map(|r| (r.amount, r.outcome));
            let created_new = match &resp {
                Resp::Ok(_, v) => {
                    original.is_some_and(|(a, o)| o == Outcome::Acked && a != amount)
                        && v["amount"].as_i64() == Some(amount)
                }
                _ => false,
            };
            assert_always!(
                !created_new,
                "a refund with a duplicate refund id never creates a second refund",
                &json!({"merchant": pkey.0, "refund_id": rkey.1, "payment_id": pkey.1,
                        "original": original.map(|(a, o)| json!({"amount": a, "outcome": o})),
                        "response": resp.summary()})
            );
            if matches!(resp, Resp::Client(..)) {
                assert_sometimes!(true, "a refund with a duplicate refund id is rejected");
            }
            return;
        }
        match &resp {
            Resp::Ok(_, v) => {
                let status = v["status"].as_str().unwrap_or("").to_owned();
                model::exploration_status("refund", &status);
                let mut s = self.state.lock();
                if let Some(r) = s.refunds.get_mut(&rkey) {
                    r.outcome = Outcome::Acked;
                    r.acked_end = Some(end);
                }
                assert_always!(
                    v["amount"].as_i64() == Some(amount),
                    "a refund response has the amount requested",
                    &json!({"merchant": pkey.0, "refund_id": rkey.1, "requested": amount, "response": v})
                );
                s.observe_refund(&rkey, &status, start, end, "refund_create", router);
                if self.merchants[pkey.0].kv && since_write > KV_TTL {
                    assert_reachable!("a KV merchant's refund succeeds after its payment's redis entry expired");
                }
            }
            Resp::Client(..) => {
                let mut s = self.state.lock();
                if let Some(r) = s.refunds.get_mut(&rkey) {
                    r.outcome = Outcome::Rejected;
                }
                let msg = resp.error_message().to_lowercase();
                if msg.contains("exceed") {
                    assert_sometimes!(true, "a refund is rejected for exceeding the refundable amount");
                }
            }
            _ => self.note_unknown("refund", &resp),
        }
    }

    fn retrieve_refund(&self, tc: &TestCase) {
        let Some(rkey) = self.draw_refund(tc) else { return };
        let router = self.draw_router(tc);
        let force_sync = tc.draw(gs::weighted_booleans(0.4));
        let start = Instant::now();
        let resp = self.http.get(
            &self.url(router, &format!("/refunds/{}?force_sync={force_sync}", rkey.1)),
            &self.key(rkey.0),
        );
        let end = Instant::now();
        note(tc, &format!("refund retrieve {} r{router} -> {}", rkey.1, resp.summary()));
        match &resp {
            Resp::Ok(_, v) => {
                let status = v["status"].as_str().unwrap_or("").to_owned();
                model::exploration_status("refund", &status);
                let mut s = self.state.lock();
                let expected_amount = s.refunds.get(&rkey).map(|r| r.amount);
                assert_always!(
                    v["amount"].as_i64() == expected_amount,
                    "a refund response has the amount requested",
                    &json!({"merchant": rkey.0, "refund_id": rkey.1, "requested": expected_amount, "response": v})
                );
                if let Some(r) = s.refunds.get_mut(&rkey) {
                    if r.outcome == Outcome::Unknown {
                        r.outcome = Outcome::Acked;
                    }
                }
                s.observe_refund(&rkey, &status, start, end, "refund_retrieve", router);
            }
            r if Self::not_found(r) => {
                let s = self.state.lock();
                if let Some(r) = s.refunds.get(&rkey) {
                    assert_always!(
                        !(r.outcome == Outcome::Acked && r.acked_end.is_some_and(|t| t < start)),
                        "an acknowledged refund is never lost",
                        &json!({"merchant": rkey.0, "refund_id": rkey.1, "payment_id": r.payment_id,
                                "router": router, "response": resp.summary()})
                    );
                }
            }
            _ => self.note_unknown("refund retrieve", &resp),
        }
    }

    fn list_payments(&self, tc: &TestCase) {
        let m = tc.draw(gs::integers::<usize>().min_value(0).max_value(self.merchants.len() - 1));
        let router = self.draw_router(tc);
        let limit = tc.draw(gs::integers::<u32>().min_value(1).max_value(50));
        let resp = self.http.get(&self.url(router, &format!("/payments/list?limit={limit}")), &self.key(m));
        let Resp::Ok(_, v) = &resp else {
            self.note_unknown("list", &resp);
            return;
        };
        let items = v["data"].as_array().cloned().unwrap_or_default();
        assert_always!(
            items.len() <= limit as usize,
            "a payment list never returns more items than its limit",
            &json!({"merchant": m, "limit": limit, "got": items.len()})
        );
        let s = self.state.lock();
        let mut seen = HashSet::new();
        for item in &items {
            let id = item["payment_id"].as_str().unwrap_or("").to_owned();
            if id.starts_with("pay_warmup") {
                continue;
            }
            let fresh = seen.insert(id.clone());
            assert_always!(
                fresh,
                "a payment list never repeats a payment",
                &json!({"merchant": m, "payment_id": id})
            );
            let key = (m, id.clone());
            let known = s.payments.get(&key);
            let amount = item["amount"].as_i64();
            assert_always!(
                known.is_some_and(|p| p.may_exist()),
                "a payment list only shows the merchant's own payments",
                &json!({"merchant": m, "payment_id": id, "amount": amount,
                        "model": known.map(|p| json!({"creates": p.creates}))})
            );
            if let Some(p) = known {
                assert_always!(
                    amount.is_some_and(|a| p.possible_amounts().contains(&a)),
                    "a payment list shows an amount the payment was created or updated with",
                    &json!({"merchant": m, "payment_id": id, "amount": amount,
                            "creates": p.creates, "updates": p.updates})
                );
            }
            if let (Some(p), Some(status)) = (known, item["status"].as_str()) {
                if payment_terminal(status) {
                    if let Some(t) = &p.terminal {
                        assert_always!(
                            t.status == status,
                            "a payment list never shows a terminal status the payment didn't reach",
                            &json!({"merchant": m, "payment_id": id, "listed": status, "terminal": t.status})
                        );
                    }
                }
            }
        }
        assert_sometimes!(!items.is_empty(), "a payment list returns payments");
    }

    /// The processor's view of money movement.
    fn audit_processor(&self) {
        let resp = self.http.get(&format!("{}/test/audit", self.processor), &[]);
        let Resp::Ok(_, v) = resp else { return };
        let double = v["double_charges"].as_array().map(|a| a.len()).unwrap_or(0);
        let over = v["over_refunds"].as_array().map(|a| a.len()).unwrap_or(0);
        assert_always!(
            double == 0,
            "the processor charges each payment at most once",
            &json!({"double_charges": v["double_charges"]})
        );
        assert_always!(
            over == 0,
            "refunds at the processor never exceed the charged amount",
            &json!({"over_refunds": v["over_refunds"]})
        );
    }

    /// Creates an API key, uses it on every router (so each caches it), then revokes it.
    fn rotate_api_key(&self, tc: &TestCase) {
        let m = tc.draw(gs::integers::<usize>().min_value(0).max_value(self.merchants.len() - 1));
        let merchant_id = self.merchants[m].id.clone();
        let router = self.draw_router(tc);
        let resp = self.http.post(
            &self.url(router, &format!("/api_keys/{merchant_id}")),
            &admin(),
            &json!({"name": "antithesis-rotating", "expiration": "2069-09-23T01:02:03.000Z"}),
        );
        let Resp::Ok(_, v) = resp else {
            self.note_unknown("api key create", &resp);
            return;
        };
        let (Some(key_id), Some(api_key)) = (v["key_id"].as_str(), v["api_key"].as_str()) else {
            return;
        };
        let rec = KeyRec { merchant: m, key_id: key_id.to_owned(), api_key: api_key.to_owned(), revoked_at: None };
        for r in 0..self.routers.len() {
            let use_resp = self.http.get(&self.url(r, "/payments/list?limit=1"), &[("api-key", api_key)]);
            assert_always!(
                !matches!(use_resp, Resp::Client(401, _)),
                "a new API key is accepted by every router",
                &json!({"merchant": m, "key_id": key_id, "router": r, "response": use_resp.summary()})
            );
        }
        let revoke_router = self.draw_router(tc);
        let revoke = self.http.call(
            reqwest::Method::DELETE,
            &self.url(revoke_router, &format!("/api_keys/{merchant_id}/{key_id}")),
            &admin(),
            None,
        );
        note(tc, &format!("revoke {key_id} via r{revoke_router} -> {}", revoke.summary()));
        let mut rec = rec;
        if matches!(revoke, Resp::Ok(..)) {
            rec.revoked_at = Some(Instant::now());
            assert_sometimes!(true, "an API key is revoked");
        } else {
            self.note_unknown("api key revoke", &revoke);
        }
        self.keys.lock().push(rec);
    }

    /// A revoked key must stop working on every router.
    fn probe_revoked_key(&self, tc: &TestCase) {
        let candidates: Vec<KeyRec> = self
            .keys
            .lock()
            .iter()
            .filter(|k| k.revoked_at.is_some_and(|t| t.elapsed() > REVOCATION_GRACE))
            .cloned()
            .collect();
        if candidates.is_empty() {
            return;
        }
        let k = &candidates[tc.draw(gs::integers::<usize>().min_value(0).max_value(candidates.len() - 1))];
        let router = self.draw_router(tc);
        let resp = self.http.get(&self.url(router, "/payments/list?limit=1"), &[("api-key", k.api_key.as_str())]);
        note(tc, &format!("probe revoked {} on r{router} -> {}", k.key_id, resp.summary()));
        if resp.unknown() {
            return;
        }
        assert_always!(
            !matches!(resp, Resp::Ok(..)),
            "a revoked API key is rejected by every router",
            &json!({"merchant": k.merchant, "key_id": k.key_id, "router": router,
                    "secs_since_revoke": k.revoked_at.map(|t| t.elapsed().as_secs_f64()),
                    "response": resp.summary()})
        );
    }

    // ------------------------------------------------------------ eventually

    fn maybe_eventually(&self, tc: &TestCase) {
        if self.eventually_enabled && tc.draw(gs::weighted_booleans(0.003)) {
            self.eventually();
        }
    }

    fn eventually(&self) -> ! {
        if self.eventually_started.swap(true, Ordering::SeqCst) {
            // Another worker is running it; it will end the timeline.
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        let _quiet = self.quiesce.write();
        log("eventually: stopping faults");
        if let Ok(cmd) = std::env::var("ANTITHESIS_STOP_FAULTS") {
            let _ = std::process::Command::new(cmd).arg("7200").status();
        }
        // A request interrupted by a fault can leave its payment's API lock held for up to
        // `redis_lock_expiry_seconds` (180 s); requests on that payment wait until it expires.
        let locks_expired_at = Instant::now() + Duration::from_secs(200);
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut healthy = false;
        while Instant::now() < deadline {
            // /health/ready also probes api.stripe.com, which has no route here; a merchant
            // API call shows the router reaches Postgres and Redis.
            healthy = (0..self.routers.len()).all(|r| {
                matches!(self.slow_http.get(&self.url(r, "/health"), &[]), Resp::Ok(..))
                    && (0..self.merchants.len()).all(|m| {
                        matches!(
                            self.slow_http.get(&self.url(r, "/payments/list?limit=1"), &self.key(m)),
                            Resp::Ok(..)
                        )
                    })
            });
            if healthy {
                break;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        log("eventually: assertions start");
        assert_always!(healthy, "every router serves requests again once faults stop", &json!({}));
        if !healthy {
            log("eventually: routers didn't recover; ending timeline");
            std::process::exit(0);
        }

        // Pending refunds are synced by the scheduler without any client action.
        let pending_deadline = Instant::now() + Duration::from_secs(240);
        let pending: Vec<(usize, String)> = {
            let s = self.state.lock();
            s.refund_order
                .iter()
                .filter(|k| {
                    s.refunds.get(*k).is_some_and(|r| {
                        r.outcome == Outcome::Acked && r.last.as_ref().is_some_and(|o| o.status == "pending")
                    })
                })
                .cloned()
                .collect()
        };
        let mut unresolved = pending.clone();
        while !unresolved.is_empty() && Instant::now() < pending_deadline {
            unresolved.retain(|k| {
                let start = Instant::now();
                let resp = self.slow_http.get(&self.url(0, &format!("/refunds/{}", k.1)), &self.key(k.0));
                let end = Instant::now();
                if let Resp::Ok(_, v) = &resp {
                    let st = v["status"].as_str().unwrap_or("").to_owned();
                    self.state.lock().observe_refund(k, &st, start, end, "eventually", 0);
                    return st == "pending";
                }
                true
            });
            if !unresolved.is_empty() {
                std::thread::sleep(Duration::from_secs(5));
            }
        }
        assert_always!(
            unresolved.is_empty(),
            "the scheduler resolves pending refunds once faults stop",
            &json!({"pending": pending.len(), "unresolved": unresolved})
        );

        // Every payment the driver knows of: still there, and in agreement with the processor.
        let keys: Vec<(usize, String)> = {
            let s = self.state.lock();
            s.order.iter().rev().take(300).cloned().collect()
        };
        let mut verified = HashSet::new();
        for key in &keys {
            let (acked, may_exist, completed, cancel) = {
                let s = self.state.lock();
                let p = &s.payments[key];
                (p.acked(), p.may_exist(), p.three_ds_completed, p.cancel_attempted)
            };
            if !may_exist {
                continue;
            }
            let (start, resp) = self.retry_until(locks_expired_at, || {
                self.slow_http.get(
                    &self.url(1 % self.routers.len(), &format!("/payments/{}?force_sync=true", key.1)),
                    &self.key(key.0),
                )
            });
            let end = Instant::now();
            let lost = acked && Self::not_found(&resp);
            assert_always!(
                !lost,
                "acknowledged payments survive once faults stop",
                &json!({"merchant": key.0, "payment_id": key.1, "response": resp.summary()})
            );
            assert_always!(
                matches!(resp, Resp::Ok(..)) || Self::not_found(&resp),
                "payment retrieve succeeds once faults stop",
                &json!({"merchant": key.0, "payment_id": key.1, "response": resp.summary()})
            );
            match &resp {
                Resp::Ok(_, v) => {
                    verified.insert(key.clone());
                    self.record_payment_response(key, v, start, end, "eventually", 1);
                    let status = v["status"].as_str().unwrap_or("");
                    if status == "succeeded" {
                        let merchant_id = &self.merchants[key.0].id;
                        if let Resp::Ok(_, l) = self.slow_http.get(
                            &format!("{}/test/lookup/{merchant_id}/{}", self.processor, key.1),
                            &[],
                        ) {
                            let charged: Vec<i64> = l["payments"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter(|p| p["status"] == "succeeded")
                                .filter_map(|p| p["amount"].as_i64())
                                .collect();
                            let amount = v["amount"].as_i64();
                            assert_always!(
                                charged.len() == 1 && amount == Some(charged[0]),
                                "once faults stop, a succeeded payment was charged exactly its amount at the processor",
                                &json!({"merchant": key.0, "payment_id": key.1, "hyperswitch_amount": amount,
                                        "processor_charges": charged})
                            );
                        }
                    }
                    if let (Some(success), false) = (completed, cancel) {
                        let expected = if success { "succeeded" } else { "failed" };
                        assert_always!(
                            status == expected,
                            "once faults stop, a synced 3DS payment agrees with the processor",
                            &json!({"merchant": key.0, "payment_id": key.1, "status": status, "processor": expected})
                        );
                    }
                }
                _ => {}
            }
        }

        // Refunds: final statuses, and the total per payment.
        let rkeys: Vec<(usize, String)> = {
            let s = self.state.lock();
            s.refund_order.iter().rev().take(400).cloned().collect()
        };
        for rkey in &rkeys {
            let (start, resp) = self.retry_until(locks_expired_at, || {
                self.slow_http.get(
                    &self.url(0, &format!("/refunds/{}?force_sync=true", rkey.1)),
                    &self.key(rkey.0),
                )
            });
            let end = Instant::now();
            if let Resp::Ok(_, v) = &resp {
                let st = v["status"].as_str().unwrap_or("").to_owned();
                self.state.lock().observe_refund(rkey, &st, start, end, "eventually", 0);
            }
        }
        {
            let s = self.state.lock();
            for key in &keys {
                s.check_refund_total(key, "eventually");
            }
        }

        // The payments list (read from Postgres) catches up with retrieve (Redis first, in
        // KV mode) once the drainer has drained.
        let list_deadline = Instant::now() + Duration::from_secs(120);
        let mut mismatches = vec![];
        while Instant::now() < list_deadline {
            mismatches = self.list_mismatches(&verified);
            if mismatches.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_secs(5));
        }
        assert_always!(
            mismatches.is_empty(),
            "once faults stop, the payments list agrees with payment retrieve",
            &json!({"mismatches": mismatches.iter().take(20).collect::<Vec<_>>(), "count": mismatches.len()})
        );

        // Revoked API keys are rejected by every router once faults stop.
        let revoked: Vec<KeyRec> = self.keys.lock().iter().filter(|k| k.revoked_at.is_some()).cloned().collect();
        let mut accepted = vec![];
        for k in &revoked {
            for r in 0..self.routers.len() {
                if let Resp::Ok(..) = self.slow_http.get(&self.url(r, "/payments/list?limit=1"), &[("api-key", k.api_key.as_str())]) {
                    accepted.push(json!({"key_id": k.key_id, "merchant": k.merchant, "router": r}));
                }
            }
        }
        assert_always!(
            accepted.is_empty(),
            "once faults stop, every router rejects revoked API keys",
            &json!({"revoked": revoked.len(), "still_accepted": accepted})
        );

        self.audit_processor();
        log("eventually: ending the timeline");
        std::process::exit(0);
    }

    /// Retries a request whose outcome is unknown (timeout, 5xx) until `until`; returns when the
    /// last attempt started, and its response.
    fn retry_until(&self, until: Instant, f: impl Fn() -> Resp) -> (Instant, Resp) {
        loop {
            let start = Instant::now();
            let resp = f();
            if !resp.unknown() || Instant::now() >= until {
                return (start, resp);
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    /// Payments whose listed status differs from the last retrieved status.
    fn list_mismatches(&self, verified: &HashSet<(usize, String)>) -> Vec<Value> {
        let mut out = vec![];
        for m in 0..self.merchants.len() {
            let resp = self.slow_http.get(&self.url(0, "/payments/list?limit=100"), &self.key(m));
            let Resp::Ok(_, v) = resp else {
                out.push(json!({"merchant": m, "error": "list failed"}));
                continue;
            };
            let s = self.state.lock();
            for item in v["data"].as_array().cloned().unwrap_or_default() {
                let id = item["payment_id"].as_str().unwrap_or("").to_owned();
                if !verified.contains(&(m, id.clone())) {
                    continue;
                }
                let Some(p) = s.payments.get(&(m, id.clone())) else { continue };
                let listed = item["status"].as_str().unwrap_or("");
                if let Some(last) = p.status() {
                    if last != listed {
                        out.push(json!({"merchant": m, "payment_id": id, "listed": listed, "retrieved": last}));
                    }
                }
            }
        }
        out
    }
}

#[hegel::concurrent_state_machine]
impl Workload {
    #[rule(groups = ["main"], weight = 6)]
    fn r_create_payment(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.create_payment(&tc);
    }

    #[rule(groups = ["main"], weight = 3)]
    fn r_confirm_payment(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.confirm_payment(&tc);
    }

    #[rule(groups = ["main"], weight = 5)]
    fn r_retrieve_payment(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.retrieve_payment(&tc);
    }

    #[rule(groups = ["main"], weight = 2)]
    fn r_complete_three_ds(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.complete_three_ds(&tc);
    }

    #[rule(groups = ["main"], weight = 2)]
    fn r_update_payment(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.update_payment(&tc);
    }

    #[rule(groups = ["main"], weight = 2)]
    fn r_cancel_payment(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.cancel_payment(&tc);
    }

    #[rule(groups = ["main"], weight = 4)]
    fn r_create_refund(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.create_refund(&tc);
    }

    #[rule(groups = ["main"], weight = 3)]
    fn r_retrieve_refund(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.retrieve_refund(&tc);
    }

    #[rule(groups = ["main"], weight = 1)]
    fn r_list_payments(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.list_payments(&tc);
    }

    #[rule(groups = ["main"], weight = 1)]
    fn r_audit_processor(&self, _tc: TestCase) {
        let _g = self.quiesce.read();
        self.audit_processor();
    }

    #[rule(groups = ["main"], weight = 1)]
    fn r_rotate_api_key(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.rotate_api_key(&tc);
    }

    #[rule(groups = ["main"], weight = 1)]
    fn r_probe_revoked_key(&self, tc: TestCase) {
        let _g = self.quiesce.read();
        self.probe_revoked_key(&tc);
    }

    #[rule(groups = ["main"])]
    fn r_eventually(&self, tc: TestCase) {
        self.maybe_eventually(&tc);
    }

    #[invariant(always_run)]
    fn i_progress(&self, _tc: TestCase) {
        // Local loop: run the eventually after a fixed time, whatever the draws decide.
        if self.eventually_after.is_some_and(|d| self.started.elapsed() >= d) {
            self.eventually();
        }
        let n = self.rounds.fetch_add(1, Ordering::Relaxed) + 1;
        if n % 200 == 0 {
            let s = self.state.lock();
            log(format!(
                "round {n}: {} payments, {} refunds, {:.0}s",
                s.payments.len(),
                s.refunds.len(),
                self.started.elapsed().as_secs_f64()
            ));
        }
    }
}

// ------------------------------------------------------------------ setup

fn wait_until(what: &str, mut f: impl FnMut() -> Result<(), String>) {
    let mut last = String::new();
    loop {
        match f() {
            Ok(()) => {
                log(format!("{what}: ok"));
                return;
            }
            Err(e) => {
                if e != last {
                    log(format!("{what}: waiting ({e})"));
                    last = e;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

fn admin() -> [(&'static str, &'static str); 2] {
    [("api-key", ADMIN_KEY), ("authorization", ADMIN_AUTH)]
}

fn setup(http: &Http, routers: &[String], processor: &str) -> Vec<Merchant> {
    for r in routers {
        wait_until(&format!("router {r} up"), || match http.get(&format!("{r}/health"), &[]) {
            Resp::Ok(..) => Ok(()),
            other => Err(other.summary()),
        });
    }
    wait_until("processor ready", || match http.get(&format!("{processor}/health"), &[]) {
        Resp::Ok(..) => Ok(()),
        other => Err(other.summary()),
    });
    let r0 = &routers[0];

    let mut org_id = String::new();
    wait_until("organization", || {
        match http.post(&format!("{r0}/organization"), &admin(), &json!({"organization_name": "antithesis"})) {
            Resp::Ok(_, v) => {
                org_id = v["organization_id"].as_str().unwrap_or("").to_owned();
                if org_id.is_empty() { Err(format!("no organization_id: {v}")) } else { Ok(()) }
            }
            other => Err(other.summary()),
        }
    });

    let mut merchants = vec![];
    for (prefix, kv) in MERCHANT_PREFIXES {
        let merchant_id = format!("{prefix}_merchant");
        let mut profile_id = String::new();
        wait_until(&format!("merchant {merchant_id}"), || {
            let body = json!({
                "merchant_id": merchant_id,
                "merchant_name": merchant_id,
                "organization_id": org_id,
                "return_url": "https://example.com/return",
                "primary_business_details": [{"country": "US", "business": "default"}],
                "metadata": {"antithesis": true},
            });
            let resp = http.post(&format!("{r0}/accounts"), &admin(), &body);
            let account = match resp {
                Resp::Ok(_, v) => v,
                _ => match http.get(&format!("{r0}/accounts/{merchant_id}"), &admin()) {
                    Resp::Ok(_, v) => v,
                    other => return Err(format!("create: {}; get: {}", resp.summary(), other.summary())),
                },
            };
            profile_id = account["default_profile"].as_str().unwrap_or("").to_owned();
            if profile_id.is_empty() { Err(format!("no default_profile: {account}")) } else { Ok(()) }
        });
        let mut api_key = String::new();
        wait_until(&format!("api key {merchant_id}"), || {
            match http.post(
                &format!("{r0}/api_keys/{merchant_id}"),
                &admin(),
                &json!({"name": "antithesis", "expiration": "2069-09-23T01:02:03.000Z"}),
            ) {
                Resp::Ok(_, v) => {
                    api_key = v["api_key"].as_str().unwrap_or("").to_owned();
                    if api_key.is_empty() { Err(format!("no api_key: {v}")) } else { Ok(()) }
                }
                other => Err(other.summary()),
            }
        });
        wait_until(&format!("connector {merchant_id}"), || {
            let pmt = |t: &str| {
                json!({"payment_method_type": t, "card_networks": ["Visa", "Mastercard"],
                       "minimum_amount": 1, "maximum_amount": 68607706,
                       "recurring_enabled": true, "installment_payment_enabled": true})
            };
            let body = json!({
                "connector_type": "payment_processor",
                "connector_name": CONNECTOR,
                "connector_label": format!("{CONNECTOR}_default"),
                "connector_account_details": {"auth_type": "HeaderKey", "api_key": "processor-key"},
                "test_mode": true,
                "disabled": false,
                "profile_id": profile_id,
                "payment_methods_enabled": [
                    {"payment_method": "card", "payment_method_types": [pmt("credit"), pmt("debit")]}
                ],
            });
            let key = [("api-key", api_key.as_str())];
            match http.post(&format!("{r0}/account/{merchant_id}/connectors"), &key, &body) {
                Resp::Ok(..) => Ok(()),
                r @ Resp::Client(..) if r.error_message().contains("already exists") => Ok(()),
                other => Err(other.summary()),
            }
        });
        if kv {
            wait_until(&format!("kv mode {merchant_id}"), || {
                match http.post(&format!("{r0}/accounts/{merchant_id}/kv"), &admin(), &json!({"kv_enabled": true})) {
                    Resp::Ok(_, v) if v["kv_enabled"].as_bool() == Some(true) => Ok(()),
                    Resp::Ok(_, v) => Err(format!("kv not enabled: {v}")),
                    other => Err(other.summary()),
                }
            });
        }
        merchants.push(Merchant { id: merchant_id, api_key, kv });
    }

    // Every router serves payments for every merchant, end to end through the processor.
    let mut n = 0;
    for (ri, r) in routers.iter().enumerate() {
        for (mi, m) in merchants.iter().enumerate() {
            wait_until(&format!("warm-up payment router {ri} merchant {mi}"), || {
                n += 1;
                let body = json!({
                    "payment_id": format!("pay_warmup_{ri}_{mi}_{n}"),
                    "amount": 100 + n, "currency": "USD", "confirm": true,
                    "capture_method": "automatic", "authentication_type": "no_three_ds",
                    "payment_method": "card", "payment_method_type": "credit",
                    "payment_method_data": card_json(Card::Succeed),
                    "return_url": "https://example.com/return",
                });
                match http.post(&format!("{r}/payments"), &[("api-key", m.api_key.as_str())], &body) {
                    Resp::Ok(_, v) if v["status"] == "succeeded" => Ok(()),
                    Resp::Ok(_, v) => Err(format!("status {}", v["status"])),
                    other => Err(other.summary()),
                }
            });
        }
    }
    merchants
}

#[hegel::main(phases = [hegel::Phase::Generate])]
fn main(tc: TestCase) {
    antithesis_sdk::antithesis_init();
    let routers = env_list("ROUTER_URLS", "http://router1:8080,http://router2:8080");
    let processor = env_list("PROCESSOR_URL", "http://processor:8090").remove(0);
    let setup_http = Http::new(Duration::from_secs(20));
    let merchants = setup(&setup_http, &routers, &processor);
    log(format!("setup complete: {merchants:?}"));
    antithesis_sdk::lifecycle::setup_complete(&json!({"routers": routers, "merchants": merchants.len()}));

    let active = std::env::var("WORKLOAD_ACTIVE_FILE").unwrap_or_else(|_| "/workload-active".into());
    let mut waited = 0u64;
    while !std::path::Path::new(&active).exists() {
        if waited % 300 == 0 {
            log(format!("waiting for {active}"));
        }
        waited += 1;
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_reachable!("the workload starts");
    log("workload starts");

    let workload = Workload {
        http: Http::new(Duration::from_secs(4)),
        slow_http: Http::new(Duration::from_secs(20)),
        routers,
        processor,
        merchants,
        state: Mutex::new(State::new()),
        keys: Mutex::new(Vec::new()),
        quiesce: RwLock::new(()),
        eventually_started: AtomicBool::new(false),
        eventually_after: std::env::var("EVENTUALLY_AFTER_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .map(Duration::from_secs),
        eventually_enabled: std::env::var("EVENTUALLY_DISABLED").map(|v| v.is_empty()).unwrap_or(true),
        started: Instant::now(),
        rounds: AtomicU64::new(0),
    };
    hegel::stateful::machine(workload)
        .steps(i64::MAX)
        .min_concurrency(2)
        .max_concurrency(6)
        .run_concurrent(tc);
}
