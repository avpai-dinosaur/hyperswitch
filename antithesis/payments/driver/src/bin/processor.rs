//! Mock card processor for the Hyperswitch Antithesis workload.
//!
//! Speaks the HTTP protocol of Hyperswitch's built-in dummy connector
//! (`crates/hyperswitch_connectors/src/connectors/dummyconnector.rs`), so the
//! router's `dummyconnector.base_url` can point here and every connector call
//! crosses a network Antithesis can fault.
//!
//! It is also the ground truth for money movement: it attributes every charge
//! to a Hyperswitch payment (from the `return_url` the router sends, which
//! embeds the payment and merchant ids) and records double charges and
//! over-refunds, which the driver reads from `/test/audit`.
//!
//! It is deliberately lenient: it never rejects a refund for exceeding the
//! charged amount, so refund-limit enforcement is left to Hyperswitch.
//!
//! The card number picks the behaviour (see `Behavior::from_card`).

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use antithesis_instrumentation as _;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};

const REFUND_PENDING_FOR: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Behavior {
    /// Authorize succeeds; refunds succeed immediately.
    Succeed,
    /// Authorize is declined.
    Decline,
    /// Authorize needs a customer redirect (3DS); `/test/complete` finishes it.
    ThreeDs,
    /// Authorize succeeds; refunds stay `processing` for a few seconds.
    RefundPending,
    /// Authorize succeeds; refunds fail.
    RefundFail,
    /// Authorize returns HTTP 500 and charges nothing.
    ServerError,
}

impl Behavior {
    fn from_card(number: &str) -> Self {
        match number {
            "4000000000000002" => Self::Decline,
            "4000003800000446" => Self::ThreeDs,
            "4242424242424242" => Self::RefundPending,
            "5555555555554444" => Self::RefundFail,
            "4000000000000119" => Self::ServerError,
            _ => Self::Succeed,
        }
    }
}

#[derive(Debug, Serialize)]
struct Payment {
    id: String,
    amount: i64,
    currency: String,
    behavior: Behavior,
    /// succeeded | failed | processing
    status: &'static str,
    merchant_id: Option<String>,
    payment_id: Option<String>,
    /// Where the customer's browser returns after a redirect (the router's callback URL).
    return_url: Option<String>,
    refunds: Vec<String>,
    refunded_succeeded: i64,
    created: String,
}

#[derive(Debug, Serialize)]
struct Refund {
    id: String,
    payment: String,
    amount: i64,
    /// succeeded | failed | processing
    status: &'static str,
    #[serde(skip)]
    ready_at: Option<Instant>,
    created: String,
}

#[derive(Default)]
struct Ledger {
    next: u64,
    payments: HashMap<String, Payment>,
    refunds: HashMap<String, Refund>,
    /// (merchant_id, payment_id) -> processor payment ids that succeeded
    charges: HashMap<(String, String), Vec<String>>,
    /// (merchant_id, payment_id) -> number of authorize requests received
    authorize_requests: HashMap<(String, String), u64>,
    double_charges: Vec<Value>,
    over_refunds: Vec<Value>,
    stats: HashMap<&'static str, u64>,
}

type Shared = Arc<Mutex<Ledger>>;

fn now_string() -> String {
    // The client only needs a string here.
    format!(
        "{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    )
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({ "error": { "code": code, "message": message, "reason": message } })),
    )
        .into_response()
}

/// `http://host/payments/{payment_id}/{merchant_id}/redirect/response/{connector}`
fn attribute(return_url: Option<&str>) -> Option<(String, String)> {
    let url = return_url?;
    let path = url.split("/payments/").nth(1)?;
    let mut parts = path.split('/');
    let payment_id = parts.next()?.to_owned();
    let merchant_id = parts.next()?.to_owned();
    (parts.next() == Some("redirect")).then_some((merchant_id, payment_id))
}

impl Ledger {
    fn id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}_{:08}", self.next)
    }

    fn bump(&mut self, stat: &'static str) {
        *self.stats.entry(stat).or_default() += 1;
    }

    /// Records a successful charge and checks it's the only one for its payment.
    fn charged(&mut self, processor_id: &str) {
        let Some(p) = self.payments.get(processor_id) else { return };
        let (Some(m), Some(pid)) = (p.merchant_id.clone(), p.payment_id.clone()) else {
            return;
        };
        let amount = p.amount;
        let list = self.charges.entry((m.clone(), pid.clone())).or_default();
        list.push(processor_id.to_owned());
        if list.len() > 1 {
            let detail = json!({
                "merchant_id": m, "payment_id": pid, "processor_payment_ids": list.clone(),
                "amount": amount,
            });
            self.double_charges.push(detail);
        }
    }

    fn refund_succeeded(&mut self, refund_id: &str) {
        let Some(r) = self.refunds.get(refund_id) else { return };
        let (payment, amount) = (r.payment.clone(), r.amount);
        let Some(p) = self.payments.get_mut(&payment) else { return };
        p.refunded_succeeded += amount;
        if p.refunded_succeeded > p.amount {
            let detail = json!({
                "processor_payment_id": p.id, "merchant_id": p.merchant_id,
                "payment_id": p.payment_id, "amount": p.amount,
                "refunded_succeeded": p.refunded_succeeded, "refunds": p.refunds,
            });
            self.over_refunds.push(detail);
        }
    }

    /// Settles refunds whose pending period is over.
    fn settle(&mut self) {
        let now = Instant::now();
        let ready: Vec<String> = self
            .refunds
            .values()
            .filter(|r| r.status == "processing" && r.ready_at.is_some_and(|t| t <= now))
            .map(|r| r.id.clone())
            .collect();
        for id in ready {
            if let Some(r) = self.refunds.get_mut(&id) {
                r.status = "succeeded";
            }
            self.refund_succeeded(&id);
        }
    }
}

fn payment_json(p: &Payment) -> Value {
    let next_action = (p.behavior == Behavior::ThreeDs && p.status == "processing").then(|| {
        json!({ "redirect_to_url": format!("http://processor:8090/dummy-connector/authorize/{}", p.id) })
    });
    json!({
        "status": p.status,
        "id": p.id,
        "amount": p.amount,
        "currency": p.currency,
        "created": p.created,
        "payment_method_type": "card",
        "next_action": next_action,
    })
}

fn refund_json(r: &Refund, payment_amount: i64, currency: &str) -> Value {
    json!({
        "id": r.id,
        "status": r.status,
        "currency": currency,
        "created": r.created,
        "payment_amount": payment_amount,
        "refund_amount": r.amount,
    })
}

async fn authorize(State(ledger): State<Shared>, Json(body): Json<Value>) -> Response {
    let amount = body["amount"].as_i64().unwrap_or(0);
    let currency = body["currency"].as_str().unwrap_or("USD").to_owned();
    let card = body["payment_method_data"]["card"]["number"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let behavior = Behavior::from_card(&card);
    let hs = attribute(body["return_url"].as_str());

    let mut l = ledger.lock();
    l.bump("authorize_requests");
    if let Some(key) = &hs {
        *l.authorize_requests.entry(key.clone()).or_default() += 1;
    } else {
        l.bump("authorize_without_return_url");
    }
    if behavior == Behavior::ServerError {
        l.bump("authorize_server_error");
        return error(StatusCode::INTERNAL_SERVER_ERROR, "DC_500", "processor unavailable");
    }
    let id = l.id("pp");
    let status = match behavior {
        Behavior::Decline => "failed",
        Behavior::ThreeDs => "processing",
        _ => "succeeded",
    };
    let payment = Payment {
        id: id.clone(),
        amount,
        currency,
        behavior,
        status,
        merchant_id: hs.as_ref().map(|(m, _)| m.clone()),
        payment_id: hs.as_ref().map(|(_, p)| p.clone()),
        return_url: body["return_url"].as_str().map(str::to_owned),
        refunds: vec![],
        refunded_succeeded: 0,
        created: now_string(),
    };
    let response = payment_json(&payment);
    l.payments.insert(id.clone(), payment);
    if status == "succeeded" {
        l.charged(&id);
    }
    if behavior == Behavior::Decline {
        return error(StatusCode::BAD_REQUEST, "DC_04", "card declined");
    }
    Json(response).into_response()
}

async fn payment_status(State(ledger): State<Shared>, Path(id): Path<String>) -> Response {
    let mut l = ledger.lock();
    l.bump("psync_requests");
    match l.payments.get(&id) {
        Some(p) => Json(payment_json(p)).into_response(),
        None => error(StatusCode::NOT_FOUND, "DC_11", "payment not found"),
    }
}

async fn refund(
    State(ledger): State<Shared>,
    Path(payment_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let amount = body["amount"].as_i64().unwrap_or(0);
    let mut l = ledger.lock();
    l.bump("refund_requests");
    let (behavior, status, payment_amount, currency) = match l.payments.get(&payment_id) {
        Some(p) => (p.behavior, p.status, p.amount, p.currency.clone()),
        None => return error(StatusCode::NOT_FOUND, "DC_11", "payment not found"),
    };
    if status != "succeeded" {
        return error(StatusCode::BAD_REQUEST, "DC_10", "payment not refundable");
    }
    let id = l.id("pr");
    let (rstatus, ready_at) = match behavior {
        Behavior::RefundPending => ("processing", Some(Instant::now() + REFUND_PENDING_FOR)),
        Behavior::RefundFail => ("failed", None),
        _ => ("succeeded", None),
    };
    let r = Refund {
        id: id.clone(),
        payment: payment_id.clone(),
        amount,
        status: rstatus,
        ready_at,
        created: now_string(),
    };
    let response = refund_json(&r, payment_amount, &currency);
    l.refunds.insert(id.clone(), r);
    if let Some(p) = l.payments.get_mut(&payment_id) {
        p.refunds.push(id.clone());
    }
    if rstatus == "succeeded" {
        l.refund_succeeded(&id);
    }
    Json(response).into_response()
}

async fn refund_status(State(ledger): State<Shared>, Path(id): Path<String>) -> Response {
    let mut l = ledger.lock();
    l.bump("rsync_requests");
    l.settle();
    let Some(r) = l.refunds.get(&id) else {
        return error(StatusCode::NOT_FOUND, "DC_12", "refund not found");
    };
    let (amount, currency) = l
        .payments
        .get(&r.payment)
        .map(|p| (p.amount, p.currency.clone()))
        .unwrap_or((0, "USD".into()));
    Json(refund_json(r, amount, &currency)).into_response()
}

async fn authorize_page(Path(id): Path<String>) -> Response {
    (StatusCode::OK, format!("<html><body>3DS challenge for {id}</body></html>")).into_response()
}

/// Test-only: the customer finishes (or abandons) the 3DS challenge.
async fn complete(
    State(ledger): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let success = body["success"].as_bool().unwrap_or(true);
    let mut l = ledger.lock();
    let Some(p) = l.payments.get_mut(&id) else {
        return error(StatusCode::NOT_FOUND, "DC_11", "payment not found");
    };
    let changed = p.status == "processing";
    if changed {
        p.status = if success { "succeeded" } else { "failed" };
    }
    let mut response = payment_json(p);
    response["return_url"] = json!(p.return_url);
    if changed && success {
        l.charged(&id);
    }
    Json(response).into_response()
}

/// Test-only: what the driver checks.
async fn audit(State(ledger): State<Shared>) -> Response {
    let mut l = ledger.lock();
    l.settle();
    let pending_refunds = l.refunds.values().filter(|r| r.status == "processing").count();
    Json(json!({
        "payments": l.payments.len(),
        "refunds": l.refunds.len(),
        "pending_refunds": pending_refunds,
        "double_charges": l.double_charges,
        "over_refunds": l.over_refunds,
        "max_authorize_requests_per_payment": l.authorize_requests.values().max().copied().unwrap_or(0),
        "stats": l.stats,
    }))
    .into_response()
}

/// Test-only: one payment's processor-side view, by Hyperswitch ids.
async fn lookup(
    State(ledger): State<Shared>,
    Path((merchant_id, payment_id)): Path<(String, String)>,
) -> Response {
    let mut l = ledger.lock();
    l.settle();
    let payments: Vec<Value> = l
        .payments
        .values()
        .filter(|p| {
            p.merchant_id.as_deref() == Some(merchant_id.as_str())
                && p.payment_id.as_deref() == Some(payment_id.as_str())
        })
        .map(|p| {
            let refunds: Vec<Value> = p
                .refunds
                .iter()
                .filter_map(|r| l.refunds.get(r))
                .map(|r| json!({ "id": r.id, "amount": r.amount, "status": r.status }))
                .collect();
            json!({ "id": p.id, "amount": p.amount, "status": p.status,
                    "refunded_succeeded": p.refunded_succeeded, "refunds": refunds })
        })
        .collect();
    Json(json!({ "payments": payments })).into_response()
}

#[tokio::main]
async fn main() {
    antithesis_sdk::antithesis_init();
    let ledger: Shared = Arc::new(Mutex::new(Ledger::default()));
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/dummy-connector/payment", post(authorize))
        .route("/dummy-connector/payments/{id}", get(payment_status))
        .route("/dummy-connector/{id}/refund", post(refund))
        .route("/dummy-connector/refunds/{id}", get(refund_status))
        .route("/dummy-connector/authorize/{id}", get(authorize_page))
        .route("/test/complete/{id}", post(complete))
        .route("/test/audit", get(audit))
        .route("/test/lookup/{merchant_id}/{payment_id}", get(lookup))
        .with_state(ledger);
    let addr: SocketAddr = "0.0.0.0:8090".parse().expect("valid address");
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind 8090");
    println!("processor listening on {addr}");
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        r = axum::serve(listener, app) => { r.expect("server"); }
        _ = shutdown => {}
        _ = term.recv() => {}
    }
}
