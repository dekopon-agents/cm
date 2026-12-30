//! Linux counters for the standing loop and each worker attempt.

use std::fmt::Display;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use opentelemetry::Context;
use opentelemetry::trace::{TraceContextExt, Tracer};
use tokio::task::JoinHandle;

use super::{EPOCH, Id, Span, Tracing};

pub(crate) struct Sampler(JoinHandle<()>);

impl Drop for Sampler {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn interval() -> Duration {
    #[cfg(debug_assertions)]
    if let Ok(value) = std::env::var("CM_TEST_HOST_MS")
        && let Some(ms @ 1..) = observed("CM_TEST_HOST_MS", value.parse())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(60)
}

/// The command thread can block for longer than a minute during a pass.
pub(crate) fn start(epoch: &Id, dir: &Path) -> Option<Sampler> {
    let parent = Context::current();
    let tracing = parent.get::<Tracing>()?;
    let tracer = tracing.tracer.clone();
    let runtime = tracing.runtime.clone();
    let epoch = epoch.to_owned();
    let dir = dir.to_owned();
    Some(Sampler(runtime.spawn(async move {
        let mut ticks = tokio::time::interval(interval());
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous = None;
        loop {
            ticks.tick().await;
            let span = tracer.start_with_context("cm.host", &parent);
            let span = Span(Some(parent.with_span(span)));
            span.text(EPOCH, epoch.as_str());
            sample(&span, &dir, &mut previous);
        }
    })))
}

// A kernel without a particular counter still gives us all the others.
fn observed<T>(source: &str, result: Result<T, impl Display>) -> Option<T> {
    result
        .inspect_err(|cause| tracing::debug!("{source}: {cause}"))
        .ok()
}

fn read(path: &str) -> Option<String> {
    observed(path, fs::read_to_string(path))
}

fn field(text: &str, name: &str) -> Option<u64> {
    let value = text.lines().find_map(|line| line.strip_prefix(name))?;
    observed(name, value.split_whitespace().next()?.parse())
}

fn load(text: &str) -> Option<f64> {
    observed("loadavg", text.split_whitespace().next()?.parse())
}

fn available(text: &str) -> Option<u64> {
    field(text, "MemAvailable:")?.checked_mul(1024)
}

fn pressure(text: &str, kind: &str) -> Option<f64> {
    let line = text
        .lines()
        .find(|line| line.split_whitespace().next() == Some(kind))?;
    let value = line
        .split_whitespace()
        .find_map(|s| s.strip_prefix("avg60="))?;
    observed("avg60", value.parse())
}

#[derive(Debug, PartialEq)]
pub(crate) struct Bytes {
    read: u64,
    written: u64,
}

impl Bytes {
    fn parse(text: &str) -> Option<Self> {
        Some(Self {
            read: field(text, "read_bytes:")?,
            written: field(text, "write_bytes:")?,
        })
    }

    pub(crate) fn read() -> Option<Self> {
        Self::parse(&read("/proc/self/io")?)
    }

    pub(crate) fn record(self, span: &Span) {
        if let Some(after) = Self::read()
            && let Some(bytes) = after.since(&self)
        {
            bytes.send(span);
        }
    }

    fn since(&self, before: &Self) -> Option<Self> {
        Some(Self {
            read: self.read.checked_sub(before.read)?,
            written: self.written.checked_sub(before.written)?,
        })
    }

    fn send(&self, span: &Span) {
        span.count("cm.disk.read_bytes", self.read);
        span.count("cm.disk.write_bytes", self.written);
    }
}

struct Disk {
    device: u64,
    bytes: Bytes,
    reads: u64,
    read_ms: u64,
    writes: u64,
    write_ms: u64,
    weighted_ms: u64,
}

struct Activity {
    bytes: Bytes,
    wait_ms: f64,
    queue: f64,
}

impl Disk {
    fn parse(text: &str, device: u64) -> Option<Self> {
        let major = libc::major(device).to_string();
        let minor = libc::minor(device).to_string();
        let mut fields = text
            .lines()
            .map(str::split_whitespace)
            .find_map(|mut row| (row.next()? == major && row.next()? == minor).then_some(row))?;
        fields.next()?; // device name
        let mut next = |skip| observed("diskstats", fields.nth(skip)?.parse::<u64>());
        // Sectors in diskstats are always 512 bytes. Skip merged requests,
        // requests in flight and unweighted busy time.
        let reads = next(0)?;
        let read = next(1)?.checked_mul(512)?;
        let read_ms = next(0)?;
        let writes = next(0)?;
        let written = next(1)?.checked_mul(512)?;
        let write_ms = next(0)?;
        let weighted_ms = next(2)?;
        Some(Self {
            device,
            bytes: Bytes { read, written },
            reads,
            read_ms,
            writes,
            write_ms,
            weighted_ms,
        })
    }

    fn since(&self, before: &Self, elapsed: Duration) -> Option<Activity> {
        if self.device != before.device || elapsed.is_zero() {
            return None;
        }
        let requests = self.reads.checked_sub(before.reads)? as f64
            + self.writes.checked_sub(before.writes)? as f64;
        let wait = self.read_ms.checked_sub(before.read_ms)? as f64
            + self.write_ms.checked_sub(before.write_ms)? as f64;
        Some(Activity {
            bytes: self.bytes.since(&before.bytes)?,
            wait_ms: if requests == 0.0 {
                0.0
            } else {
                wait / requests
            },
            queue: self.weighted_ms.checked_sub(before.weighted_ms)? as f64
                / elapsed.as_secs_f64()
                / 1000.0,
        })
    }
}

fn activity(
    previous: &mut Option<(Instant, Disk)>,
    disk: Option<Disk>,
    now: Instant,
) -> Option<Activity> {
    // A missing reading breaks the interval, just like a new device or a reset.
    let (then, before) = std::mem::replace(previous, disk.map(|disk| (now, disk)))?;
    let (_, current) = previous.as_ref()?;
    current.since(&before, now.duration_since(then))
}

fn sample(span: &Span, dir: &Path, previous: &mut Option<(Instant, Disk)>) {
    for resource in ["io", "cpu", "memory"] {
        if let Some(text) = read(&format!("/proc/pressure/{resource}")) {
            for kind in ["some", "full"] {
                if let Some(value) = pressure(&text, kind) {
                    span.number(format!("cm.pressure.{resource}.{kind}.avg60"), value);
                }
            }
        }
    }
    if let Some(value) = read("/proc/loadavg").and_then(|s| load(&s)) {
        span.number("cm.load1", value);
    }
    if let Some(bytes) = read("/proc/meminfo").and_then(|s| available(&s)) {
        span.count("cm.memory.available_bytes", bytes);
    }
    if let Some(stat) = observed("state filesystem", rustix::fs::statvfs(dir)) {
        span.count(
            "cm.disk.free_bytes",
            stat.f_bfree.saturating_mul(stat.f_frsize),
        );
        span.count(
            "cm.disk.total_bytes",
            stat.f_blocks.saturating_mul(stat.f_frsize),
        );
    }
    let now = Instant::now();
    let disk = observed("state device", dir.metadata())
        .and_then(|meta| Disk::parse(&read("/proc/diskstats")?, meta.dev()));
    if let Some(activity) = activity(previous, disk, now) {
        activity.bytes.send(span);
        span.number("cm.disk.wait_ms", activity.wait_ms);
        span.number("cm.disk.queue", activity.queue);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_counters_and_partial_files() {
        let some = "some avg10=0.20 avg60=13.62 avg300=14.24 total=56331491266\n";
        let both = format!("{some}full avg10=19.04 avg60=12.16 avg300=10.43 total=13635295473\n");
        assert_eq!(pressure(some, "some"), Some(13.62));
        assert_eq!(pressure(some, "full"), None);
        assert_eq!(pressure(&both, "full"), Some(12.16));
        assert_eq!(pressure("some avg10=0.01 avg60=", "some"), None);
        assert_eq!(load("19.36 23.32 18.12 4/1581 2163163\n"), Some(19.36));
        let mem = "MemTotal: 129447864 kB\nMemFree: 30047640 kB\nMemAvailable: 109458736 kB\n";
        assert_eq!(available(mem), Some(109458736 * 1024));
        assert_eq!(available("MemFree: 30047640 kB\n"), None);
    }

    #[test]
    fn process_io_counts_storage_bytes_since_the_attempt_started() {
        let io = "rchar: 7088\nwchar: 8\nsyscr: 10\nsyscw: 1\nread_bytes: 4096\nwrite_bytes: 16384\ncancelled_write_bytes: 4096\n";
        let before = Bytes::parse(io).unwrap();
        let after = Bytes::parse("read_bytes: 12288\nwrite_bytes: 20480\n").unwrap();
        assert_eq!(
            after.since(&before),
            Some(Bytes {
                read: 8192,
                written: 4096
            })
        );
        assert_eq!(before.since(&after), None);
        assert_eq!(Bytes::parse("read_bytes: 42\nwrite_bytes:"), None);
    }

    #[test]
    fn disk_activity_needs_consecutive_readings_of_the_same_device() {
        let stats = "  8  0 sda 100 0 800 520 230 1 2700 455 0 944 1161 0 0 0 0 0 0\n\
                     8  1 sda1 90 2 720 510 220 0 2600 400 0 910 1100\n";
        let next = "8 1 sda1 92 3 760 515 223 2 2656 412 1 950 2600\n";
        let device = libc::makedev(8, 1);
        assert!(Disk::parse(stats, libc::makedev(9, 1)).is_none());
        assert!(Disk::parse("8 1 sda1 92 3 760 515 223 2 2656 412 1 950", device).is_none());
        let mut previous = None;
        let mut now = Instant::now();
        let mut tick = |text, dev| {
            now += Duration::from_secs(2);
            activity(&mut previous, Disk::parse(text, dev), now)
        };
        assert!(tick(stats, device).is_none());
        let busy = tick(next, device).unwrap();
        assert_eq!(
            busy.bytes,
            Bytes {
                read: 40 * 512,
                written: 56 * 512
            }
        );
        assert_eq!(busy.wait_ms, 3.4);
        assert_eq!(busy.queue, 0.75);
        let idle = tick(next, device).unwrap();
        assert_eq!((idle.wait_ms, idle.queue), (0.0, 0.0));
        assert!(tick(stats, device).is_none()); // reset
        assert!(tick("", device).is_none());
        assert!(tick(next, device).is_none());
        assert!(tick(stats, device).is_none());
        assert!(tick(stats, libc::makedev(8, 0)).is_none());
        assert!(tick(stats, device).is_none());
        assert!(tick(next, device).is_some());
    }

    #[test]
    fn forwarding_without_a_collector_starts_no_sampler() {
        let epoch = "demo".parse().unwrap();
        let forward = super::super::Forward(http::HeaderMap::new());
        let _guard = Context::new().with_value(forward).attach();
        assert!(start(&epoch, Path::new("state")).is_none());
    }
}
