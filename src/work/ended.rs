//! Close the claim of a worker that ended without closing it.

use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use super::{Held, Report, Signer, Unsent, answered};
use crate::api::types;
use crate::error::Error;
use crate::telemetry::Reserved;

/// How the claim was closed.
pub(crate) enum Closed {
    /// With the report the worker had saved, by its route.
    Sent(&'static str),
    /// Given back, with this reason.
    Released(String),
}

/// Sends the report kept in `dir`, or gives the claim back if there is none or the API refuses
/// it. A ship keeps no report, so it has no `dir`. Each call is sent once. Until the API has
/// answered, the claim and the saved report both stay for the next pass, as they do if the
/// report cannot be read.
///
/// It is an ordinary release, which spends an attempt: a card that kills its own worker must
/// not start for ever.
pub(crate) async fn close(held: &Held, dir: Option<&Path>) -> Result<Closed, Error> {
    let mut reason =
        "the worker ended without reporting, as one does when it is killed or its computer restarts"
            .to_owned();
    let mut refused = None;
    if let Some(dir) = dir {
        match Unsent::read(dir) {
            Ok(kept) => match kept.send(Duration::ZERO).await {
                Ok(_) => {
                    Unsent::remove(dir)?;
                    return Ok(Closed::Sent(kept.report.route()));
                }
                Err(Error::Landing(stop)) => {
                    reason = stop.to_string();
                    refused = Some(dir);
                }
                Err(Error::Refused(problem)) => {
                    reason = format!(
                        "the worker ended with its {} unsent, and the API refused it: {problem}",
                        kept.report.route()
                    );
                    refused = Some(dir);
                }
                Err(error) => return Err(error),
            },
            Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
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
