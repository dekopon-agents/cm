//! How each export of cm's own spans ended, for the log of the loop that made it or started the
//! worker that did. A command no loop started keeps nothing.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SpanData, SpanExporter};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::error::Error;
use crate::id::Id;
use crate::spawn::Spec;

/// The file the loop gives a worker for its results. Its first line is the path of the worker's
/// log, whose lock says whether the worker still runs. Each line after it is an [`Exported`].
pub(super) const RESULTS: &str = "CM_TRACES_RESULTS";

#[derive(Deserialize, Serialize)]
pub(crate) struct Exported {
    /// When it ended: workers overlap, and the loop takes their results in this order.
    pub(crate) at: SystemTime,
    pub(crate) address: String,
    pub(crate) error: Option<String>,
}

/// Where this process's results go, once known.
pub(super) type Reader = Arc<OnceLock<To>>;

#[derive(Debug)]
pub(super) enum To {
    /// This process is the loop. Its workers leave theirs in `dir`.
    Loop {
        dir: PathBuf,
        results: UnboundedSender<Exported>,
    },
    /// A loop started this process and reads this file.
    File(PathBuf),
}

/// The file of the loop that started this process, if one did.
pub(super) fn reader(file: Option<OsString>) -> Reader {
    Arc::new(file.map_or_else(OnceLock::new, |file| To::File(file.into()).into()))
}

pub(super) fn listen(reader: &Reader, dir: &Path) -> Option<UnboundedReceiver<Exported>> {
    let (results, received) = unbounded_channel();
    let dir = dir.to_owned();
    (reader.set(To::Loop { dir, results }).is_ok()).then_some(received)
}

/// Gives a worker its file. A worker whose file cannot be made runs all the same.
pub(super) fn hand_over(reader: &Reader, command: &mut Spec, launch: &Id, log: &Path) {
    let Some(To::Loop { dir, .. }) = reader.get() else {
        return;
    };
    let path = dir.join(launch.as_str());
    let made = || {
        let log = std::path::absolute(log).map_err(|e| Error::io(log, e))?;
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        std::fs::write(&path, line(&log)?).map_err(|e| Error::io(&path, e))?;
        Ok::<_, Error>(())
    };
    match made() {
        Ok(()) => {
            command.env(RESULTS, path);
        }
        Err(error) => crate::run::logging::diagnostic!(
            "cm run: cannot make the file for how a worker's trace exports end: {error}"
        ),
    }
}

fn line(record: &impl Serialize) -> Result<String, Error> {
    let record = serde_json::to_string(record).map_err(|e| Error::Input(e.to_string()))?;
    Ok(record + "\n")
}

/// The collector's address as the log may show it, and who reads the results.
#[derive(Debug)]
pub(super) struct Report {
    pub(super) address: String,
    pub(super) reader: Reader,
}

impl Report {
    fn ended(&self, error: Option<String>) {
        let export = |error| Exported {
            at: SystemTime::now(),
            address: self.address.clone(),
            error,
        };
        match self.reader.get() {
            None => {}
            Some(To::Loop { results, .. }) => {
                // It fails only once the loop has ended, with no pass left to log this.
                let _ = results.send(export(error));
            }
            Some(To::File(path)) => {
                // One write, so the loop never finds two results mixed. The loop made the file.
                let left = line(&export(error)).and_then(|line| {
                    (std::fs::OpenOptions::new().append(true).open(path))
                        .and_then(|mut file| file.write_all(line.as_bytes()))
                        .map_err(|e| Error::io(path, e))
                });
                if let Err(error) = left {
                    eprintln!("cm: cannot leave the loop how a trace export ended: {error}");
                }
            }
        }
    }
}

/// The SDK drops an export that outlasts its limit, and a collector that never answers can
/// make one last that long.
struct Underway<'a>(Option<&'a Report>);

impl Drop for Underway<'_> {
    fn drop(&mut self) {
        if let Some(report) = self.0 {
            report.ended(Some("the export was cut off before it ended".to_owned()));
        }
    }
}

/// The exporter as it is, with each result reported.
#[derive(Debug)]
pub(super) struct Reported<E> {
    pub(super) exporter: E,
    pub(super) report: Report,
}

impl<E: SpanExporter> SpanExporter for Reported<E> {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let mut underway = Underway(Some(&self.report));
        let result = self.exporter.export(batch).await;
        underway.0 = None;
        self.report
            .ended(result.as_ref().err().map(ToString::to_string));
        result
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.exporter.shutdown_with_timeout(timeout)
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.exporter.shutdown()
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.exporter.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.exporter.set_resource(resource);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Silent;

    impl SpanExporter for Silent {
        async fn export(&self, _: Vec<SpanData>) -> OTelSdkResult {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn an_export_the_sdk_cuts_off_counts_as_failed() {
        let reader = reader(None);
        let mut results = listen(&reader, Path::new("unused")).unwrap();
        let exporter = Reported {
            exporter: Silent,
            report: Report {
                address: "http://collector.invalid/".to_owned(),
                reader,
            },
        };
        let export = exporter.export(Vec::new());
        let cut = tokio::time::timeout(Duration::from_millis(1), export).await;
        assert!(cut.is_err());
        let error = results.try_recv().unwrap().error;
        assert_eq!(
            error.as_deref(),
            Some("the export was cut off before it ended")
        );
        assert!(results.try_recv().is_err(), "reported twice");
    }
}
