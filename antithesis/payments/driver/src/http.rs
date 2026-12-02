//! Blocking HTTP client for the router, the admin API and the mock processor.

use std::time::Duration;

use reqwest::{blocking::Client, Method};
use serde_json::Value;

/// What a request returned, as the driver sees it.
#[derive(Debug, Clone)]
pub enum Resp {
    /// 2xx with a JSON body (or `Value::Null` if the body wasn't JSON).
    Ok(u16, Value),
    /// 3xx (redirect responses from callback endpoints).
    Redirect(u16),
    /// 4xx: the request was rejected. The outcome is known: nothing happened.
    Client(u16, Value),
    /// 5xx: the outcome is unknown.
    Server(u16, String),
    /// No response (timeout, connection refused or reset): the outcome is unknown.
    Transport(String),
}

impl Resp {
    pub fn ok(&self) -> Option<&Value> {
        match self {
            Resp::Ok(_, v) => Some(v),
            _ => None,
        }
    }

    /// The outcome is unknown: the request may or may not have taken effect.
    pub fn unknown(&self) -> bool {
        matches!(self, Resp::Server(..) | Resp::Transport(_))
    }

    /// Hyperswitch error code such as `IR_06` or `HE_01`, for 4xx responses.
    pub fn error_code(&self) -> Option<String> {
        match self {
            Resp::Client(_, v) => v["error"]["code"].as_str().map(str::to_owned),
            _ => None,
        }
    }

    pub fn error_message(&self) -> String {
        match self {
            Resp::Client(_, v) => v["error"]["message"].as_str().unwrap_or("").to_owned(),
            Resp::Server(_, s) | Resp::Transport(s) => s.chars().take(300).collect(),
            _ => String::new(),
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Resp::Ok(s, v) => match (v["status"].as_str(), v["amount"].as_i64()) {
                (Some(st), Some(a)) => format!("{s} {st} amount={a}"),
                (Some(st), None) => format!("{s} {st}"),
                _ => format!("{s}"),
            },
            Resp::Redirect(s) => format!("{s}"),
            Resp::Client(s, _) => format!(
                "{s} {} {}",
                self.error_code().unwrap_or_default(),
                self.error_message()
            ),
            Resp::Server(s, b) => format!("{s} {}", b.chars().take(200).collect::<String>()),
            Resp::Transport(e) => format!("transport: {}", e.chars().take(200).collect::<String>()),
        }
    }
}

pub struct Http {
    client: Client,
}

impl Http {
    pub fn new(timeout: Duration) -> Self {
        let client = Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_millis(1500))
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Duration::from_secs(10))
            .build()
            .expect("http client");
        Http { client }
    }

    pub fn call(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Resp {
        let mut req = self.client.request(method, url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        match req.send() {
            Err(e) => Resp::Transport(format!("{e:?}")),
            Ok(resp) => {
                let status = resp.status().as_u16();
                let text = match resp.text() {
                    Ok(t) => t,
                    // The status arrived but the body didn't: for a 2xx we can't read the
                    // result, so the outcome is unknown.
                    Err(e) if status < 300 => return Resp::Transport(format!("body: {e:?}")),
                    Err(_) => String::new(),
                };
                match status {
                    200..=299 => Resp::Ok(status, serde_json::from_str(&text).unwrap_or(Value::Null)),
                    300..=399 => Resp::Redirect(status),
                    // actix's slow-request timer answers 408 with an empty body when a
                    // request head doesn't arrive in time: nothing was processed.
                    408 if text.trim().is_empty() => Resp::Transport("408 request timeout (not processed)".into()),
                    400..=499 => {
                        Resp::Client(status, serde_json::from_str(&text).unwrap_or(Value::Null))
                    }
                    _ => Resp::Server(status, text),
                }
            }
        }
    }

    pub fn get(&self, url: &str, headers: &[(&str, &str)]) -> Resp {
        self.call(Method::GET, url, headers, None)
    }

    pub fn post(&self, url: &str, headers: &[(&str, &str)], body: &Value) -> Resp {
        self.call(Method::POST, url, headers, Some(body))
    }
}
