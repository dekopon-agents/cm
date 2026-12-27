//! Optional account and admission responses for model-launch fixtures.
use super::{Request, StandIn};
use serde_json::{Value, json};

pub(super) type Handler = Box<dyn Fn(&Request, usize) -> (u16, String) + Send>;

pub fn accounts(names: &[&str]) -> String {
    let accounts: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let provider = if *name == "codex" {
                "openai-chatgpt-subscription"
            } else {
                "anthropic-subscription"
            };
            json!({
                "account":name, "provider":provider, "place":i+1, "logins":[],
                "reserves":{"five_hour":0.0,"weekly":10.0}, "credential":{"state":"live"},
                "made":1000,"made_by":"admin","changed":2000,"changed_by":"admin","reason":"fixture"
            })
        })
        .collect();
    json!({"accounts":accounts}).to_string()
}

pub fn answer(req: &Request) -> Value {
    let body = req.json();
    let mut reply = json!({"permission":"hold","candidates":[]});
    for login in body["logins"].as_array().unwrap() {
        let name = login["account"].as_str().unwrap();
        let mut candidate = json!({"account":name,"permission":"hold"});
        let hold = if login["signed_out"] == true {
            Some(("signed_out", "signed out".into()))
        } else if login.get("refused_at").is_some() {
            Some(("refused", "the vendor refused: usage limit".into()))
        } else if let Some(windows) = login["reading"]["windows"].as_array() {
            windows.iter().find_map(|window| {
                let used = window["used_percent"].as_f64().unwrap();
                match window["window"].as_str()? {
                    "five_hour" if used >= 100. => {
                        Some(("five_hour", format!("5-hour gauge: {used}% 5-hour")))
                    }
                    "weekly" if used >= if name == "codex" { 95. } else { 90. } => {
                        Some(("weekly", format!("weekly gauge: {used}% weekly")))
                    }
                    _ => None,
                }
            })
        } else {
            Some(("unread", "weekly gauge unread".into()))
        };
        if let Some((kind, reason)) = hold {
            candidate["held_by"] = json!(kind);
            candidate["reason"] = json!(reason);
        } else if reply["permission"] == "hold" {
            candidate["permission"] = json!("start");
            candidate["reason"] = json!("room for one job");
            reply["permission"] = json!("start");
            reply["account"] = json!(name);
        } else {
            candidate["permission"] = json!("not_read");
            candidate["reason"] = json!("another login comes first");
        }
        reply["candidates"].as_array_mut().unwrap().push(candidate);
    }
    reply
}

pub fn grant(name: &str, until: u64) -> String {
    json!({"permission":"push_through","account":name,"until":until,"candidates":[
        {"account":name,"permission":"push_through","reason":"temporary permission"}
    ]})
    .to_string()
}

/// A later ask can see a withdrawal even when the first grant has time left.
pub fn after_grant(req: &Request, n: usize, withdraw: bool) -> (u16, String) {
    let reply = match (req.method.as_str(), n) {
        ("GET", _) => accounts(&["codex"]),
        (_, 0) => grant("codex", 4102444800),
        _ if withdraw => json!({"permission":"hold","candidates":[{
            "account":"codex","permission":"hold","reason":"paid permission withdrawn","held_by":"weekly"
        }]}).to_string(),
        _ => answer(req).to_string(),
    };
    (200, reply)
}

impl StandIn {
    pub fn quota(&self) {
        self.quota.lock().unwrap().get_or_insert_with(|| {
            Box::new(|req, _| {
                if req.method == "GET" {
                    (
                        200,
                        accounts(&[
                            "codex",
                            "claude:testing",
                            "claude:spent",
                            "claude:judge",
                            "claude:test",
                            "claude:one",
                            "claude:two",
                            "claude:three",
                            "claude:four",
                            "claude:backup",
                            "claude:second",
                            "claude:blue",
                            "claude:green",
                            "claude:account",
                            "claude:demo",
                            "claude:example",
                            "claude:other",
                            "claude:blue%team",
                            "claude:shared",
                            "claude:gone",
                            "claude:lost",
                            "claude:custom",
                        ]),
                    )
                } else {
                    (200, answer(req).to_string())
                }
            })
        });
    }

    pub fn on_quota(&self, handler: impl Fn(&Request, usize) -> (u16, String) + Send + 'static) {
        *self.quota.lock().unwrap() = Some(Box::new(handler));
    }

    pub fn admissions(&self) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|r| r.path.ends_with("/quota/admit"))
            .collect()
    }

    pub fn other_requests(&self) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|r| !r.quota_read())
            .collect()
    }
}

impl Request {
    pub fn quota_read(&self) -> bool {
        (self.path == "/v1/quota/accounts" && self.method == "GET")
            || self.path.ends_with("/quota/admit")
    }
}

pub fn assert_scope(request: &Request, scope: &str) {
    use base64::Engine;
    let payload = request
        .header("authorization")
        .unwrap()
        .split('.')
        .nth(1)
        .unwrap();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["scope"],
        scope
    );
}

/// A detached worker leaves a record after cm has sent its evidence, before dispatch.
pub fn refuse_during_admit(
    api: &StandIn,
    state: &std::path::Path,
    settings: &std::path::Path,
    hold: &'static str,
) {
    let key = super::sha256(&format!("{}\0{}", api.url, settings.display()));
    let dir = state.join("refusals").join(key);
    api.on_quota(move |req, _| {
        if req.method == "GET" {
            return (200, accounts(&["codex"]));
        }
        std::fs::create_dir_all(&dir).unwrap();
        let record = json!({"account":"codex","at":std::time::SystemTime::now(),"used_tokens":false,"hold":hold});
        std::fs::write(dir.join("earlier.json"), record.to_string()).unwrap();
        (200, grant("codex", 4102444800))
    });
}
