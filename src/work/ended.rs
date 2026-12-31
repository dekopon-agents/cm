//! Close the claim of a worker that ended without closing it.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;

use super::{Held, Report, Signer, Unsent, answered};
use crate::api::types;
use crate::error::Error;
use crate::setup;
use crate::telemetry::Reserved;

/// How the claim was closed.
pub(crate) enum Closed {
    /// With the report the worker had saved, by its route.
    Sent(&'static str),
    /// Given back, with this reason.
    Released(String),
}

pub(crate) struct Files {
    pub dir: PathBuf,
    pub refusal: PathBuf,
}

/// Sends the saved report, or gives the claim back if there is none or the API refuses
/// it. A ship keeps no report. Each call is sent once. Until the API has
/// answered, the claim and the saved report both stay for the next pass, as they do if the
/// report cannot be read.
///
/// It is an ordinary release, which spends an attempt: a card that kills its own worker must
/// not start for ever.
pub(crate) async fn close(held: &Held, files: Option<Files>) -> Result<Closed, Error> {
    let mut reason =
        "the agent ended without reporting, as one does when it is killed or its computer restarts"
            .to_owned();
    let mut refused = None;
    if let Some(Files { dir, refusal }) = &files {
        let kept = match Unsent::read(dir) {
            Ok(kept) => Some(kept),
            Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some((_, recorded)) = setup::read::<String>(refusal)? {
            reason = recorded;
            refused = kept.map(|_| dir);
        } else if let Some(mut kept) = kept {
            match kept.resend(dir, Duration::ZERO).await {
                Ok(_) => {
                    Unsent::remove(dir)?;
                    return Ok(Closed::Sent(kept.report.route()));
                }
                Err(Error::Landing(stop)) => {
                    reason = stop.to_string();
                    refused = Some(dir);
                }
                Err(Error::Refused(problem)) => {
                    reason = kept.report.refusal(&problem);
                    setup::write(refusal, &reason)?;
                    refused = Some(dir);
                }
                Err(error) => return Err(error),
            }
        }
    }
    let report = Report::release(types::Closing {
        reason: reason.clone(),
        usage: None,
    });
    let trace = Reserved::new();
    let answer = answered(
        held,
        Signer::Run,
        &report,
        held.launch(None),
        &trace,
        Duration::ZERO,
    )
    .await;
    if let Some(dir) = refused
        && matches!(answer, Ok(_) | Err(Error::Refused(_)))
    {
        Unsent::remove(dir)?;
    }
    answer.map(|_| Closed::Released(reason))
}
