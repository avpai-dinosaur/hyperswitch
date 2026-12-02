//! What the driver has seen, and the checks over it.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use antithesis_sdk::{assert_always, assert_sometimes};
use serde_json::{json, Value};

/// Card behaviours, as the mock processor maps card numbers (see processor.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Card {
    Succeed,
    Decline,
    ThreeDs,
    RefundPending,
    RefundFail,
    ProcessorError,
}

impl Card {
    pub const ALL: [Card; 6] = [
        Card::Succeed,
        Card::Decline,
        Card::ThreeDs,
        Card::RefundPending,
        Card::RefundFail,
        Card::ProcessorError,
    ];

    pub fn number(self) -> &'static str {
        match self {
            Card::Succeed => "4111111111111111",
            Card::Decline => "4000000000000002",
            Card::ThreeDs => "4000003800000446",
            Card::RefundPending => "4242424242424242",
            Card::RefundFail => "5555555555554444",
            Card::ProcessorError => "4000000000000119",
        }
    }
}

pub fn payment_terminal(status: &str) -> bool {
    matches!(status, "succeeded" | "failed" | "cancelled" | "expired")
}

pub fn refund_terminal(status: &str) -> bool {
    matches!(status, "succeeded" | "failed")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Outcome {
    Acked,
    Rejected,
    Unknown,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Create {
    pub amount: i64,
    pub outcome: Outcome,
}

#[derive(Clone, Debug)]
pub struct Obs {
    pub status: String,
    pub end: Instant,
    pub source: &'static str,
}

#[derive(Clone, Debug)]
pub struct Payment {
    pub merchant: usize,
    pub id: String,
    pub card: Card,
    pub creates: Vec<Create>,
    /// Amount updates sent before confirmation, in order.
    pub updates: Vec<Create>,
    pub created_at: Instant,
    pub last_write: Instant,
    pub terminal: Option<Obs>,
    pub last: Option<Obs>,
    pub connector_txn_id: Option<String>,
    pub refunds: Vec<String>,
    pub cancel_attempted: bool,
    /// The driver started finishing the 3DS challenge (keeps cancels and a second attempt away).
    pub three_ds_attempted: bool,
    /// When a create of this payment was acknowledged (or a read first showed it exists).
    pub acked_end: Option<Instant>,
    /// The driver finished the 3DS challenge at the processor with this outcome.
    pub three_ds_completed: Option<bool>,
}

impl Payment {
    /// Amounts the payment can show: the create's and every update's that wasn't rejected.
    /// Concurrent updates commit in any order, and lists read Postgres, which can lag.
    pub fn possible_amounts(&self) -> Vec<i64> {
        let mut amounts = self.created_amounts();
        amounts.extend(self.updates.iter().filter(|u| u.outcome != Outcome::Rejected).map(|u| u.amount));
        amounts
    }

    /// Amounts the create can have set: the acknowledged create's, else any unknown one's.
    fn created_amounts(&self) -> Vec<i64> {
        let acked: Vec<i64> = self
            .creates
            .iter()
            .filter(|c| c.outcome == Outcome::Acked)
            .map(|c| c.amount)
            .collect();
        if !acked.is_empty() {
            return acked;
        }
        self.creates
            .iter()
            .filter(|c| c.outcome == Outcome::Unknown)
            .map(|c| c.amount)
            .collect()
    }

    pub fn acked(&self) -> bool {
        self.creates.iter().any(|c| c.outcome == Outcome::Acked)
    }

    pub fn may_exist(&self) -> bool {
        self.creates.iter().any(|c| c.outcome != Outcome::Rejected)
    }

    /// The payment's amount, if the model knows it exactly (no updates, one possible create).
    pub fn amount(&self) -> Option<i64> {
        let a = self.possible_amounts();
        (a.len() == 1).then(|| a[0])
    }

    pub fn status(&self) -> Option<&str> {
        self.last.as_ref().map(|o| o.status.as_str())
    }
}

#[derive(Clone, Debug)]
pub struct Refund {
    pub merchant: usize,
    pub id: String,
    pub payment_id: String,
    pub amount: i64,
    pub outcome: Outcome,
    pub acked_end: Option<Instant>,
    pub terminal: Option<Obs>,
    pub last: Option<Obs>,
}

#[derive(Default)]
pub struct State {
    pub payments: HashMap<(usize, String), Payment>,
    /// Payment keys in creation order.
    pub order: Vec<(usize, String)>,
    pub refunds: HashMap<(usize, String), Refund>,
    pub refund_order: Vec<(usize, String)>,
    pub next_payment: u64,
    pub next_refund: u64,
    pub next_amount: i64,
}

impl State {
    pub fn new() -> Self {
        State { next_amount: 10_000, ..Default::default() }
    }

    pub fn fresh_amount(&mut self) -> i64 {
        self.next_amount += 1;
        self.next_amount
    }

    /// Records a payment status that a response reported, and checks it against what
    /// earlier responses reported.
    pub fn observe_payment(
        &mut self,
        key: &(usize, String),
        status: &str,
        start: Instant,
        end: Instant,
        source: &'static str,
        router: usize,
    ) {
        let Some(p) = self.payments.get_mut(key) else { return };
        let obs = Obs { status: status.to_owned(), end, source };
        let terminal = payment_terminal(status);
        let first = p.terminal.as_ref().map(|t| (t.status.clone(), t.source, t.end));
        if terminal {
            assert_always!(
                first.as_ref().is_none_or(|(s, _, _)| s == status),
                "a payment never reports two different terminal statuses",
                &json!({
                    "merchant": key.0, "payment_id": key.1, "first": first.as_ref().map(|f| &f.0),
                    "first_source": first.as_ref().map(|f| f.1), "now": status, "now_source": source,
                    "router": router,
                })
            );
            if p.terminal.is_none() {
                p.terminal = Some(obs.clone());
            }
        }
        // A read that started after a terminal status was reported must still see it.
        let left = !terminal && first.as_ref().is_some_and(|(_, _, end)| *end < start);
        assert_always!(
            !left,
            "a payment never leaves a terminal status",
            &json!({
                "merchant": key.0, "payment_id": key.1, "terminal": first.as_ref().map(|f| &f.0),
                "terminal_source": first.as_ref().map(|f| f.1), "now": status, "now_source": source,
                "router": router,
            })
        );
        p.last = Some(obs);
    }

    pub fn observe_refund(
        &mut self,
        key: &(usize, String),
        status: &str,
        start: Instant,
        end: Instant,
        source: &'static str,
        router: usize,
    ) {
        let Some(r) = self.refunds.get_mut(key) else { return };
        let obs = Obs { status: status.to_owned(), end, source };
        let terminal = refund_terminal(status);
        let first = r.terminal.as_ref().map(|t| (t.status.clone(), t.source, t.end));
        if terminal {
            assert_always!(
                first.as_ref().is_none_or(|(s, _, _)| s == status),
                "a refund never reports two different terminal statuses",
                &json!({
                    "merchant": key.0, "refund_id": key.1, "payment_id": r.payment_id,
                    "first": first.as_ref().map(|f| &f.0), "first_source": first.as_ref().map(|f| f.1),
                    "now": status, "now_source": source, "router": router,
                })
            );
            if r.terminal.is_none() {
                r.terminal = Some(obs.clone());
            }
        }
        let left = !terminal && first.as_ref().is_some_and(|(_, _, end)| *end < start);
        assert_always!(
            !left,
            "a refund never leaves a terminal status",
            &json!({
                "merchant": key.0, "refund_id": key.1, "payment_id": r.payment_id,
                "terminal": first.as_ref().map(|f| &f.0), "now": status, "now_source": source,
                "router": router,
            })
        );
        r.last = Some(obs);
        if status == "succeeded" {
            let pkey = (key.0, r.payment_id.clone());
            self.check_refund_total(&pkey, source);
        }
    }

    /// Refunds Hyperswitch reported as succeeded never add up to more than the payment.
    pub fn check_refund_total(&self, pkey: &(usize, String), source: &'static str) {
        let Some(p) = self.payments.get(pkey) else { return };
        let Some(amount) = p.amount() else { return };
        let succeeded: Vec<(&str, i64)> = p
            .refunds
            .iter()
            .filter_map(|rid| self.refunds.get(&(pkey.0, rid.clone())))
            .filter(|r| r.terminal.as_ref().is_some_and(|t| t.status == "succeeded"))
            .map(|r| (r.id.as_str(), r.amount))
            .collect();
        let total: i64 = succeeded.iter().map(|(_, a)| a).sum();
        assert_always!(
            total <= amount,
            "succeeded refunds never exceed the payment amount",
            &json!({
                "merchant": pkey.0, "payment_id": pkey.1, "amount": amount,
                "refunded": total, "refunds": succeeded, "source": source,
            })
        );
    }

    /// Checks the fields of a payment response against the model.
    pub fn check_payment_body(&self, key: &(usize, String), body: &Value, source: &'static str) {
        let Some(p) = self.payments.get(key) else { return };
        let amounts = p.possible_amounts();
        let got = body["amount"].as_i64();
        assert_always!(
            got.is_some_and(|a| amounts.contains(&a)),
            "a payment response has the amount it was created with",
            &json!({
                "merchant": key.0, "payment_id": key.1, "got": got, "expected_one_of": amounts,
                "creates": p.creates, "updates": p.updates, "source": source,
            })
        );
        let status = body["status"].as_str().unwrap_or("");
        if status == "succeeded" {
            let received = body["amount_received"].as_i64();
            assert_always!(
                received == got,
                "a succeeded payment has received its full amount",
                &json!({
                    "merchant": key.0, "payment_id": key.1, "amount": got,
                    "amount_received": received, "source": source,
                })
            );
        }
    }
}

/// Seconds since `t`, for details.
pub fn secs(t: Instant) -> f64 {
    t.elapsed().as_secs_f64()
}

pub fn exploration_status(kind: &str, status: &str) {
    // One property per status reached, so the run shows which states the workload reaches.
    match (kind, status) {
        ("payment", "succeeded") => assert_sometimes!(true, "a payment succeeds"),
        ("payment", "failed") => assert_sometimes!(true, "a payment fails"),
        ("payment", "cancelled") => assert_sometimes!(true, "a payment is cancelled"),
        ("payment", "processing") => assert_sometimes!(true, "a payment is processing"),
        ("payment", "requires_customer_action") => {
            assert_sometimes!(true, "a payment waits for customer action")
        }
        ("payment", "requires_confirmation") => {
            assert_sometimes!(true, "a payment waits for confirmation")
        }
        ("refund", "succeeded") => assert_sometimes!(true, "a refund succeeds"),
        ("refund", "failed") => assert_sometimes!(true, "a refund fails"),
        ("refund", "pending") => assert_sometimes!(true, "a refund is pending"),
        _ => {}
    }
}

pub const KV_TTL: Duration = Duration::from_secs(180);
