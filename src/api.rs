//! Campaign API mode: `cm --mode api` talks to a Campaign API service through
//! the client generated from that service's registered handlers.
//!
//! API mode is selected explicitly and never falls back to Git. Before the
//! first request that could change anything, and again before a command is
//! resent, cm reads three public routes and refuses unless the service serves
//! the scope catalog and JWT claims schema bundled in this build and reports
//! the handler schema this build's client was generated from. A command whose
//! reply is lost is resent once with the same command ID and the same bytes;
//! any complete HTTP reply ends the retry.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use campaign_api_client::apis::configuration::Configuration;
use campaign_api_client::apis::{Error as ClientError, default_api};
use campaign_api_client::models::{
    AttemptView, CardView, CreateCampaignBody, ReconciliationBody, RevisionCommandBody,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const SCOPE_CATALOG: &[u8] = include_bytes!("../schemas/auth/scopes.v1.json");
const JWT_SCHEMA: &[u8] = include_bytes!("../schemas/auth/jwt-claims.v1.schema.json");

/// SHA-256 of the handler-derived OpenAPI document the linked client was
/// generated from. A service reporting any other schema is refused.
pub const BOUND_OPENAPI_SHA256: &str =
    "11ccfbf71b5105e4108cfd92986ac2047063c74cbdeda7b2774b14029b13dc73";

const POLLS: u32 = 40;
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The API-mode options as given on the command line.
pub struct Options<'a> {
    pub endpoint: Option<SocketAddr>,
    pub schema_sha256: Option<&'a str>,
    pub token_file: Option<&'a Path>,
    pub campaign: Option<&'a str>,
}

/// The commands bound in this build.
pub enum Call {
    Init,
    Next { card: Option<String>, act: bool },
    Launch { card: String },
    Attempt { attempt: String },
    Sync,
}

/// A refusal: what rule, why, and what to do next.
#[derive(Debug)]
pub struct Refusal {
    pub rule: &'static str,
    pub cause: String,
    pub next: String,
}

impl Refusal {
    pub fn new(rule: &'static str, cause: impl Into<String>, next: impl Into<String>) -> Self {
        Self {
            rule,
            cause: cause.into(),
            next: next.into(),
        }
    }
}

/// What a command prints, and its exit code.
#[derive(Default)]
pub struct Output {
    pub fields: Map<String, Value>,
    pub lines: Vec<String>,
    pub exit: u8,
}

struct Transport {
    origin: String,
    http: reqwest::blocking::Client,
    client: Configuration,
    campaign: String,
}

fn configure(cause: impl Into<String>) -> Refusal {
    Refusal::new(
        "api-mode",
        cause,
        "Supply --api-endpoint, --api-token-file and --api-campaign with --mode api.",
    )
}

impl Transport {
    fn new(options: &Options<'_>) -> Result<Self, Refusal> {
        let endpoint = options
            .endpoint
            .ok_or_else(|| configure("Campaign API mode requires --api-endpoint"))?;
        if !endpoint.ip().is_loopback() || endpoint.port() == 0 {
            return Err(configure(
                "the Campaign API endpoint must be a loopback IP address and a nonzero port",
            ));
        }
        if options
            .schema_sha256
            .is_some_and(|pin| pin != BOUND_OPENAPI_SHA256)
        {
            return Err(Refusal::new(
                "api-compatibility",
                format!(
                    "this cm build's client was generated from handler schema {BOUND_OPENAPI_SHA256}, not the --api-schema-sha256 given"
                ),
                "Use the cm build generated from the service's handler schema.",
            ));
        }
        let campaign = options
            .campaign
            .ok_or_else(|| configure("Campaign API mode requires --api-campaign"))?;
        let token_file = options
            .token_file
            .ok_or_else(|| configure("Campaign API mode requires --api-token-file"))?;
        let token = std::fs::read_to_string(token_file)
            .map_err(|e| configure(format!("cannot read {}: {e}", token_file.display())))?;
        let http = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| configure(format!("cannot build the HTTP client: {e}")))?;
        let origin = format!("http://{endpoint}");
        Ok(Self {
            client: Configuration {
                base_path: origin.clone(),
                user_agent: Some(concat!("cm/", env!("CARGO_PKG_VERSION")).to_owned()),
                client: http.clone(),
                basic_auth: None,
                oauth_access_token: None,
                bearer_access_token: Some(token.trim().to_owned()),
                api_key: None,
            },
            origin,
            http,
            campaign: campaign.to_owned(),
        })
    }

    fn public(&self, path: &str) -> Result<Vec<u8>, Refusal> {
        let unreachable = |why: String| {
            Refusal::new(
                "api-compatibility",
                format!("Campaign API compatibility GET {path} failed: {why}"),
                "Check the endpoint; nothing was sent that could change state.",
            )
        };
        let response = self
            .http
            .get(format!("{}{path}", self.origin))
            .send()
            .map_err(|e| unreachable(e.to_string()))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(unreachable(format!("HTTP {}", response.status())));
        }
        response
            .bytes()
            .map(|b| b.to_vec())
            .map_err(|e| unreachable(e.to_string()))
    }

    /// Public reads only. Refuses unless the catalog, the claims schema and
    /// the handler schema are exactly the ones this build was made for.
    fn preflight(&self) -> Result<(), Refusal> {
        let mismatch = |cause: String| {
            Refusal::new(
                "api-compatibility",
                cause,
                "Use a cm build and a service made for the same catalog and handler schema; nothing was sent that could change state.",
            )
        };
        for (path, name, bundled) in [
            ("/auth/scopes.json", "scope catalog", SCOPE_CATALOG),
            ("/auth/jwt.schema.json", "JWT claims schema", JWT_SCHEMA),
        ] {
            let served = self.public(path)?;
            if served != bundled {
                return Err(mismatch(format!(
                    "Campaign API {name} mismatch: this cm bundles SHA-256 {:x}, the service serves {:x}",
                    Sha256::digest(bundled),
                    Sha256::digest(&served)
                )));
            }
        }
        let lineage: Value = serde_json::from_slice(&self.public("/health/lineage")?)
            .map_err(|e| mismatch(format!("Campaign API lineage is not JSON: {e}")))?;
        let served = lineage["openapi_sha256"].as_str().unwrap_or_default();
        if served != BOUND_OPENAPI_SHA256 {
            return Err(mismatch(format!(
                "Campaign API handler schema mismatch: this cm's client was generated from SHA-256 {BOUND_OPENAPI_SHA256}, the service reports {served:?}"
            )));
        }
        Ok(())
    }

    /// One typed call. A complete HTTP reply, accepted or refused, is final.
    /// With no reply the outcome is unknown: check compatibility again and
    /// make the identical call once more.
    fn call<T, E>(
        &self,
        what: &str,
        call: impl Fn(&Configuration) -> Result<T, ClientError<E>>,
    ) -> Result<T, Refusal> {
        let lost = match call(&self.client) {
            Ok(value) => return Ok(value),
            Err(ClientError::Reqwest(error)) => error,
            Err(error) => return Err(refused(what, error)),
        };
        self.preflight().map_err(|refusal| {
            Refusal::new(
                refusal.rule,
                format!(
                    "{what}: no reply ({lost}); the outcome is unknown and the retry was not sent: {}",
                    refusal.cause
                ),
                refusal.next,
            )
        })?;
        call(&self.client).map_err(|error| match error {
            ClientError::Reqwest(error) => Refusal::new(
                "api-outcome-unknown",
                format!("{what}: no reply after one identical retry ({error})"),
                "Run the same command again; it resends the same command ID, which the service deduplicates.",
            ),
            error => refused(what, error),
        })
    }

    fn attempt(&self, attempt: &str) -> Result<AttemptView, Refusal> {
        self.call("getAttempt", |c| {
            default_api::get_attempt(c, &self.campaign, attempt)
        })
    }

    /// Poll one attempt until it settles or reports a hold.
    fn follow(&self, attempt: &str) -> Result<AttemptView, Refusal> {
        let mut view = self.attempt(attempt)?;
        for _ in 0..POLLS {
            if view.phase == "SETTLED" || view.hold.is_some() {
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
            view = self.attempt(attempt)?;
        }
        Ok(view)
    }
}

fn refused<E>(what: &str, error: ClientError<E>) -> Refusal {
    match error {
        ClientError::ResponseError(response) => {
            let problem: Value = serde_json::from_str(&response.content).unwrap_or(Value::Null);
            let message = problem["message"].as_str().unwrap_or(&response.content);
            Refusal::new(
                "api-refused",
                format!("{what}: HTTP {}: {message}", response.status.as_u16()),
                "Read the refusal; cm sent nothing else.",
            )
        }
        other => Refusal::new(
            "api-response",
            format!("{what}: unreadable reply: {other}"),
            "Check that the service and this cm build were made for the same handler schema.",
        ),
    }
}

fn hold_text(hold: &Option<Box<campaign_api_client::models::Hold>>) -> Option<String> {
    let hold = hold.as_ref()?;
    Some(format!(
        "held: {} ({}); next: {} by {}; resumes on: {}",
        hold.reason, hold.detail, hold.next_action, hold.next_actor, hold.resume_evidence
    ))
}

fn attempt_output(view: &AttemptView) -> Output {
    let mut out = Output::default();
    out.lines.push(format!(
        "attempt {} operation {} {}",
        view.attempt_id, view.operation_id, view.phase
    ));
    if let Some(native) = &view.native_id {
        out.lines.push(format!("native {native}"));
    }
    out.lines.extend(hold_text(&view.hold));
    out.fields.insert(
        "attempt".into(),
        serde_json::to_value(view).unwrap_or(Value::Null),
    );
    out
}

fn card_line(card: &CardView) -> String {
    let state = match (hold_text(&card.hold), &card.next_action) {
        (Some(hold), _) => hold,
        (None, Some(next)) => format!("next: {next}"),
        _ => "nothing to do".to_owned(),
    };
    format!(
        "{} {} r{}: {state}",
        card.card_id, card.phase, card.revision
    )
}

/// The coordinator's next cm command for a Card, when there is one.
fn action(card: &CardView) -> Option<String> {
    match (card.hold.as_ref(), card.next_action.as_ref()) {
        (Some(hold), _) if hold.reason == "original-operation-unresolved" => {
            Some("sync".to_owned())
        }
        (Some(_), _) => None,
        (None, Some(next)) if next == "startSession" => Some(format!("launch {}", card.card_id)),
        (None, Some(next)) => Some(format!("{next} {}", card.card_id)),
        (None, None) => None,
    }
}

/// Run one API-mode command.
pub fn run(options: &Options<'_>, call: Call) -> Result<Output, Refusal> {
    let transport = Transport::new(options)?;
    transport.preflight()?;
    let campaign = transport.campaign.as_str();
    match call {
        Call::Init => {
            let body = CreateCampaignBody::new(
                format!("cm-init-{campaign}"),
                campaign.to_owned(),
                campaign.to_owned(),
            );
            let view = transport.call("createCampaign", |c| {
                default_api::create_campaign(c, body.clone())
            })?;
            let mut out = Output::default();
            out.lines.push(format!(
                "campaign {} {} r{}",
                view.campaign_id, view.phase, view.revision
            ));
            out.fields.insert("campaign".into(), json!(view));
            Ok(out)
        }
        Call::Next { card, act } => {
            let view = transport.call("getReadiness", |c| {
                default_api::get_readiness(c, campaign, card.as_deref())
            })?;
            let mut out = Output::default();
            if act {
                let mut actions: Vec<String> = view.cards.iter().filter_map(action).collect();
                actions.dedup();
                out.exit = u8::from(!actions.is_empty());
                out.lines = actions;
            } else {
                out.lines = view.cards.iter().map(card_line).collect();
            }
            out.fields.insert("readiness".into(), json!(view));
            Ok(out)
        }
        Call::Launch { card } => {
            let current =
                transport.call("getCard", |c| default_api::get_card(c, campaign, &card))?;
            let attempt = match (current.phase.as_str(), &current.attempt_id) {
                ("ready", _) => {
                    // The command ID is a function of the Card revision being
                    // launched, so a rerun after an unknown outcome is a retry.
                    let body = RevisionCommandBody::new(
                        format!("cm-launch-{campaign}-{card}-r{}", current.revision),
                        current.revision,
                    );
                    let accepted = transport.call("startSession", |c| {
                        default_api::start_session(c, campaign, &card, body.clone())
                    })?;
                    accepted.attempt_id
                }
                (_, Some(attempt)) => attempt.clone(),
                (phase, _) => {
                    return Err(Refusal::new(
                        "api-refused",
                        format!("card {card} is {phase}; only a ready card can be launched"),
                        "Approve the card first.",
                    ));
                }
            };
            Ok(attempt_output(&transport.follow(&attempt)?))
        }
        Call::Attempt { attempt } => Ok(attempt_output(&transport.attempt(&attempt)?)),
        Call::Sync => {
            let view = transport.call("getReadiness", |c| {
                default_api::get_readiness(c, campaign, None)
            })?;
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let mut out = Output::default();
            let mut attempts = Vec::new();
            for card in &view.cards {
                let unresolved = card
                    .hold
                    .as_ref()
                    .is_some_and(|h| h.reason == "original-operation-unresolved");
                let (Some(operation), true) = (&card.operation_id, unresolved) else {
                    continue;
                };
                let body = ReconciliationBody::new(
                    format!("cm-sync-{operation}-{nonce}"),
                    operation.clone(),
                );
                let accepted = transport.call("requestReconciliation", |c| {
                    default_api::request_reconciliation(c, campaign, body.clone())
                })?;
                let followed = transport.follow(&accepted.attempt_id)?;
                out.lines.extend(attempt_output(&followed).lines);
                attempts.push(json!(followed));
            }
            if attempts.is_empty() {
                out.lines.push("nothing to reconcile".to_owned());
            }
            out.fields.insert("attempts".into(), Value::Array(attempts));
            Ok(out)
        }
    }
}
