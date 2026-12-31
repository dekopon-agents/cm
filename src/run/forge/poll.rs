//! One ship pass, one viewer and one representation (gh api's default JSON).
//! Only the REST contribution to the required checks survives a read.
use super::{Failed, Forge, Pull, Reply, Rules, invoke, no_rules, read};
use crate::git::Oid;
use crate::spawn::Class;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::Duration;

struct Page {
    path: String,
    tag: String,
    contexts: BTreeSet<String>,
}

#[derive(Default)]
pub(in crate::run) struct Poll {
    caller: Option<(u64, String)>,
    page: Option<Page>,
    pending: Option<String>,
    waiting: Vec<String>,
    saved: usize,
    probes: usize,
    unchanged: usize,
    stopped: bool,
    delay: Duration,
}

#[derive(Clone, Copy)]
pub(in crate::run) enum Hint {
    Checks,
    Merge,
}

#[derive(Deserialize, Serialize)]
struct Runs {
    total_count: usize,
    check_runs: Vec<Run>,
}

#[derive(Deserialize, Serialize)]
struct Run {
    name: String,
    status: String,
}

#[derive(Deserialize, Serialize)]
struct Merge {
    merged: bool,
}

struct Response<'a> {
    status: u16,
    headers: &'a str,
    body: &'a str,
}

impl<'a> Response<'a> {
    // gh prints the status with LF and the headers with CRLF.
    fn parse(text: &'a str) -> Result<Self, Failed> {
        let bad = || Failed::Other("gh api --include returned incomplete HTTP headers".into());
        let (line, rest) = text.split_once('\n').ok_or_else(bad)?;
        let status = line
            .split_whitespace()
            .nth(1)
            .ok_or_else(bad)?
            .parse()
            .map_err(|e| Failed::Other(format!("gh api HTTP status: {e}")))?;
        let mut body = rest;
        loop {
            let (field, tail) = body.split_once('\n').ok_or_else(bad)?;
            body = tail;
            if field.trim_end_matches('\r').is_empty() {
                break;
            }
            if !field.contains(':') {
                return Err(bad());
            }
        }
        Ok(Self {
            status,
            headers: &rest[..rest.len() - body.len()],
            body,
        })
    }

    fn header(&self, key: &str) -> Option<&'a str> {
        self.headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find_map(|(name, value)| name.eq_ignore_ascii_case(key).then(|| value.trim()))
    }

    fn tag(&self) -> Option<&'a str> {
        let tag = self.header("etag")?;
        let quoted = quoted_tag(tag);
        let opaque = quoted.strip_prefix('"')?.strip_suffix('"')?;
        (opaque.bytes().all(|b| b.is_ascii_graphic() && b != b'"')).then_some(tag)
    }

    fn unchanged(&self, tag: Option<&str>) -> bool {
        self.status == 304
            && tag.is_some()
            && self.tag().map(quoted_tag) == tag.map(quoted_tag)
            && self.body.trim().is_empty()
            && self.header("link").is_none()
    }
}

// If-None-Match uses weak comparison. GitHub can omit W/ on the 304.
// Keep the original validator for the next request.
fn quoted_tag(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

impl Poll {
    pub(in crate::run) fn stop(&mut self, why: &str) {
        if !self.stopped {
            if self.caller.is_some() {
                eprintln!("cm run: ship: staying on minute reads: {why}");
            }
            self.stopped = true;
            self.page = None;
            self.pending = None;
        }
    }

    pub(in crate::run) fn report(&self) {
        if self.probes != 0 {
            eprintln!(
                "cm run: ship: {} rules reads saved, {} hints ({} unchanged)",
                self.saved, self.probes, self.unchanged
            );
        }
    }

    pub(in crate::run) fn delayed(&self) -> bool {
        !self.delay.is_zero()
    }

    pub(in crate::run) fn delay(&mut self) -> Duration {
        std::mem::take(&mut self.delay)
    }

    pub(in crate::run) fn available(&self) -> bool {
        self.probes < self.saved && !self.stopped
    }

    fn throttle(&mut self, response: &Response<'_>, failure: Option<&str>) {
        let exhausted = response.header("x-ratelimit-remaining") == Some("0");
        let retry = response.header("retry-after");
        let limited = response.status == 429
            || (response.status == 403 && response.body.contains("rate limit"));
        if retry.is_none() && !exhausted && !limited {
            return;
        }
        let mut why = format!("forge rate limit (HTTP {})", response.status);
        if let Some(failure) = failure {
            why.push_str(": ");
            why.push_str(failure);
        }
        if self.stopped {
            eprintln!("cm run: ship: {why}");
        } else {
            self.stop(&why);
        }
        let mut seconds = 60;
        if let Some(after) = retry {
            match after.parse::<u64>() {
                Ok(delay) => seconds = delay,
                Err(error) => eprintln!("cm run: ship: Retry-After: {error}"),
            }
        }
        if exhausted && let Some(reset) = response.header("x-ratelimit-reset") {
            match reset.parse::<i64>() {
                Ok(at) => {
                    seconds = seconds.max(
                        at.saturating_sub(time::OffsetDateTime::now_utc().unix_timestamp())
                            .max(0) as u64,
                    )
                }
                Err(error) => eprintln!("cm run: ship: rate limit reset: {error}"),
            }
        }
        self.delay = self.delay.max(Duration::from_secs(seconds));
    }

    fn get(
        forge: &Forge<'_>,
        path: &str,
        tag: Option<&str>,
        paginate: bool,
    ) -> Result<Reply, Failed> {
        let mut args = vec!["api", path, "--include"];
        if paginate {
            args.push("--paginate");
        }
        let header;
        if let Some(tag) = tag {
            header = format!("If-None-Match: {tag}");
            args.extend(["-H", &header]);
        }
        let class = if paginate { Class::Local } else { Class::Probe };
        invoke(forge.dir, class, &args)
    }

    fn pages<'a>(&mut self, reply: &'a Reply) -> Result<Vec<Response<'a>>, Failed> {
        let Some(text) = reply.text.strip_prefix("HTTP/") else {
            return Err(Failed::Other(
                reply
                    .failure
                    .clone()
                    .unwrap_or_else(|| "gh api: missing HTTP status".into()),
            ));
        };
        let mut pages = Vec::new();
        for part in text.split("\nHTTP/") {
            let response = Response::parse(part)?;
            self.throttle(&response, reply.failure.as_deref());
            if response.status == 401 {
                return Err(Failed::Auth("gh api: HTTP 401".into()));
            }
            pages.push(response);
        }
        // gh exits 1 on HTTP 304. The caller must match the validator.
        if let [Response { status: 304, .. }] = pages.as_slice() {
            return Ok(pages);
        }
        if let Some(why) = &reply.failure {
            return Err(Failed::Other(why.clone()));
        }
        if let Some(page) = pages.iter().find(|p| p.status != 200) {
            return Err(Failed::Other(format!(
                "gh api: unexpected HTTP {}",
                page.status
            )));
        }
        if pages
            .last()
            .and_then(|p| p.header("link"))
            .is_some_and(|link| link.contains("rel=\"next\""))
        {
            return Err(Failed::Other("gh api: missing next page".into()));
        }
        Ok(pages)
    }

    pub(in crate::run) fn observe(&mut self, pull: &Pull) {
        let Some(id) = pull.repository_id else {
            self.stop("no repository ID");
            return;
        };
        let (repository, viewer) = self.caller.get_or_insert_with(|| (id, pull.viewer.clone()));
        if *repository != id || *viewer != pull.viewer {
            self.stop("forge caller or repository changed");
        }
    }

    pub(in crate::run) fn rules(
        &mut self,
        forge: &Forge<'_>,
        pull: &Pull,
    ) -> Result<Rules, Failed> {
        self.observe(pull);
        if pull.repository_id.is_none() {
            return forge.rules(pull);
        }
        match self.branch_rules(forge, pull) {
            Err(Failed::Other(said)) if no_rules(&said) => {
                self.stop("branch rules unavailable");
                Ok(Rules::Unavailable)
            }
            read => read,
        }
    }

    fn branch_rules(&mut self, forge: &Forge<'_>, pull: &Pull) -> Result<Rules, Failed> {
        let path = forge.rules_path(pull);
        let cached = self.page.take().filter(|page| page.path == path);
        let tag = cached.as_ref().map(|page| page.tag.as_str());
        let reply = Self::get(forge, &path, tag, true)?;
        let pages = self.pages(&reply)?;
        let mut required = pull.protection_checks();
        let validator = match pages.as_slice() {
            [response] if response.status == 304 => {
                let page =
                    cached.ok_or_else(|| Failed::Other(format!("{path}: no cached page")))?;
                if !response.unchanged(Some(&page.tag)) {
                    // This 304 saved no room for a hint. Spend the ordinary read
                    // now, without a validator. No cached page can reach here twice.
                    self.stop("unusable rules validator on HTTP 304");
                    if self.delayed() {
                        return Err(Failed::Other(format!("{path}: throttled HTTP 304")));
                    }
                    return self.branch_rules(forge, pull);
                }
                required.extend(page.contexts.iter().cloned());
                if !self.stopped {
                    self.page = Some(page);
                    self.saved += 1;
                }
                return Ok(Rules::Required(required));
            }
            [response] if response.header("link").is_none() => response.tag(),
            _ => None,
        };
        let rules = pages
            .iter()
            .map(|page| read(page.body, &path))
            .collect::<Result<_, _>>()?;
        let contexts = Forge::contexts(rules, &path)?;
        required.extend(contexts.iter().cloned());
        if let Some(tag) = validator
            && !self.stopped
        {
            self.page = Some(Page {
                path,
                tag: tag.to_owned(),
                contexts,
            });
        } else {
            self.stop("branch rules lack a single validated page");
        }
        Ok(Rules::Required(required))
    }

    pub(in crate::run) fn waiting_for(&mut self, names: Vec<String>) {
        self.waiting = names;
    }

    /// Reserve before invoking gh. Use the immutable repository ID so a renamed
    /// repository cannot add a redirect. Never paginate an optional read.
    pub(in crate::run) fn hint(
        &mut self,
        forge: &Forge<'_>,
        head: &Oid,
        hint: Hint,
    ) -> Result<bool, Failed> {
        let Some((id, _)) = &self.caller else {
            return Ok(false);
        };
        if !self.available() {
            return Ok(false);
        }
        self.probes += 1;
        let (path, tag) = match hint {
            Hint::Checks => (
                format!("repositories/{id}/commits/{head}/check-runs?per_page=100"),
                self.pending.take(),
            ),
            Hint::Merge => (format!("repositories/{id}/pulls/{}", forge.number), None),
        };
        let reply = Self::get(forge, &path, tag.as_deref(), false)?;
        let pages = self.pages(&reply)?;
        let [response] = pages.as_slice() else {
            return Err(Failed::Other(format!("{path}: expected one page")));
        };
        if self.stopped {
            return Ok(false);
        }
        if response.status == 304 {
            if !response.unchanged(tag.as_deref()) {
                return Err(Failed::Other(format!("{path}: unmatched HTTP 304")));
            }
            self.unchanged += 1;
            self.pending = tag;
            return Ok(false);
        }
        let Some(tag) = response.tag() else {
            self.stop("hint has no validator");
            return Ok(false);
        };
        match hint {
            Hint::Merge => Ok(read::<Merge>(response.body, &path)?.merged),
            Hint::Checks => {
                let runs: Runs = read(response.body, &path)?;
                if response.header("link").is_some() || runs.total_count != runs.check_runs.len() {
                    self.stop("incomplete check runs");
                    return Ok(false);
                }
                // A required status or a summary job that hasn't started yet
                // can be absent even when every listed run has finished.
                let done = !self.waiting.is_empty()
                    && self.waiting.iter().all(|name| {
                        let mut matching = runs
                            .check_runs
                            .iter()
                            .filter(|run| run.name == *name)
                            .peekable();
                        matching.peek().is_some() && matching.all(|run| run.status == "completed")
                    });
                self.pending = Some(tag.to_owned());
                Ok(done)
            }
        }
    }
}
