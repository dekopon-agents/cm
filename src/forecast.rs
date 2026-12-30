//! Receipts are public while the forecast itself stays sealed.
use crate::api::{self, types};
use crate::plan::{self, call, with};
use crate::{Ctx, Error, Id};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Live cards show only receipts to keep predictions hidden from agents.
    /// Shipped, cancelled or replaced cards show the forecast and the outcome.
    ///
    /// Uses the read token. One request per 32 rows and one per revealed card.
    /// No agent starts. Example: cm forecast list
    List,
}

/// The loop keeps only file hashes, even for revealed rows.
pub(crate) async fn rows<T>(
    epoch: &Id,
    mut keep: impl FnMut(types::ForecastRow) -> T,
) -> Result<Vec<T>, Error> {
    let read = with(epoch, "read")?;
    let mut after = None;
    let mut rows = Vec::new();
    loop {
        let page = call!(read, list_forecasts, epoch.as_str(), after)?;
        rows.extend(page.forecasts.into_iter().map(&mut keep));
        let Some(next) = page.next else {
            return Ok(rows);
        };
        if after.is_some_and(|last| next <= last) {
            return Err(Error::BadReply {
                operation: "list_forecasts",
                why: "cursor did not advance".into(),
            });
        }
        after = Some(next);
    }
}

pub(crate) async fn list(ctx: &Ctx) -> Result<(), Error> {
    #[derive(serde::Serialize)]
    struct Row {
        #[serde(flatten)]
        row: types::ForecastRow,
        #[serde(skip_serializing_if = "Option::is_none")]
        end: Option<types::StateView>,
    }
    let epoch = ctx.epoch()?;
    let mut listed = Vec::new();
    for row in rows(epoch, std::convert::identity).await? {
        let end = if row.session.is_some() || !row.forecast.is_empty() {
            Some(
                plan::view(epoch, &row.card.parse().map_err(Error::Input)?)
                    .await?
                    .detail
                    .standing,
            )
        } else {
            None
        };
        let row = Row { row, end };
        if ctx.json {
            listed.push(row);
        } else {
            ctx.answer(&row)?;
        }
    }
    if ctx.json {
        ctx.answer(&listed)?;
    }
    Ok(())
}
