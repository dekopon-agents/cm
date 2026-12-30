//! Consume a bounded terminal line in memory. Only the Remote Control
//! indicator (OSC 8 on /rc) can supply a screen link. A URL in ordinary text
//! could be part of a previous conversation.
use super::{Login, Report};
use crate::api::types::OperatorActivity;
use crate::tokens::now;

const CODE: &str = "https://claude.ai/code/";

pub(super) fn bridge_link(id: &str) -> Option<String> {
    let url = format!("{CODE}{id}");
    valid_link(&url).then_some(url)
}

pub(super) fn valid_link(url: &str) -> bool {
    url.strip_prefix(CODE)
        .and_then(|path| path.strip_prefix("session_"))
        .is_some_and(|id| {
            (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Esc,
    Csi,
    Osc(Vec<u8>),
    Overflow,
}

#[derive(Default)]
pub(super) struct Screen {
    escape: Escape,
    line: Vec<u8>,
    hyperlink: Option<(String, usize)>,
    linked: bool,
    redraw: bool,
    dirty: bool,
    pub(super) disconnected: bool,
    pub(super) check_login: bool,
    pub(super) missing_session: bool,
}

impl Screen {
    pub(super) fn link(&mut self, report: &mut Report, link: String) {
        self.linked = true;
        self.disconnected = false;
        self.missing_session = false;
        report.link = Some(link);
    }

    pub(super) fn observe(&mut self, bytes: &[u8], report: &mut Report) {
        for &b in bytes {
            self.dirty = true;
            match &mut self.escape {
                Escape::Text => match b {
                    27 => self.escape = Escape::Esc,
                    b'\r' | b'\n' => {
                        self.finish(report);
                        self.redraw = b == b'\r';
                    }
                    _ if self.line.len() < 2048 => self.line.push(b),
                    _ => {}
                },
                Escape::Esc => {
                    self.escape = match b {
                        b'[' => Escape::Csi,
                        b']' => Escape::Osc(Vec::new()),
                        _ => Escape::Text,
                    }
                }
                Escape::Csi if (0x40..=0x7e).contains(&b) => {
                    if matches!(b, b'C' | b'G') && self.line.len() < 2048 {
                        self.line.push(b' ');
                    } else if matches!(b, b'H' | b'J' | b'K' | b'A' | b'B') {
                        self.finish(report);
                        self.redraw = true;
                    }
                    self.escape = Escape::Text;
                }
                Escape::Csi => {}
                Escape::Osc(data) if b == 7 || (b == b'\\' && data.last() == Some(&27)) => {
                    let text = String::from_utf8_lossy(data);
                    if let Some((_, url)) = text
                        .trim_end_matches('\x1b')
                        .strip_prefix("8;")
                        .and_then(|s| s.split_once(';'))
                    {
                        let next = valid_link(url).then(|| (url.to_owned(), self.line.len()));
                        if url.is_empty()
                            && let Some((link, start)) = self.hyperlink.take()
                            && self.line.get(start..).map(<[u8]>::trim_ascii) == Some(b"/rc")
                        {
                            status(&self.line[..start], report);
                            self.link(report, link);
                            report.login = Some(Login::Ready);
                        }
                        self.hyperlink = next;
                    }
                    self.escape = Escape::Text;
                }
                Escape::Osc(data) if data.len() < 256 => data.push(b),
                Escape::Osc(_) => self.escape = Escape::Overflow,
                Escape::Overflow if b == 7 || b == b'\\' => self.escape = Escape::Text,
                Escape::Overflow => {}
            }
        }
    }

    fn finish(&mut self, report: &mut Report) {
        self.inspect(report, false);
        self.line.clear();
        self.hyperlink = None;
    }

    /// A prompt waiting for input may never end in a newline. Inspect a
    /// quiet terminal without consuming a partial line or escape sequence.
    pub(super) fn idle(&mut self, report: &mut Report) {
        if matches!(self.escape, Escape::Text) && self.hyperlink.is_none() {
            self.inspect(report, true);
        }
    }

    fn inspect(&mut self, report: &mut Report, idle: bool) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        let line = String::from_utf8_lossy(&self.line);
        let line = line.trim();
        const DISCONNECTED: &[&str] = &[
            "Remote Control disconnected",
            "Remote Control is disconnected",
            "Remote Control is offline",
            "Remote Control disabled",
            "Remote Control connection lost",
            "Remote Control failed",
            "Remote Control reconnecting",
            "Remote Control isn't connected",
            "Remote Control could not",
            "/rc disconnected",
            "/rc failed",
            "Another connection took over this session",
            "This session was ended or archived",
            "The server no longer reports this session",
        ];
        if (idle || self.redraw) && DISCONNECTED.contains(&line) {
            self.disconnected = true;
            report.link = None;
            return;
        }
        let sign_in = matches!(
            line,
            "Select login method:" | "Select login method" | "Not logged in" | "Please run /login"
        ) || line.ends_with("Not logged in · run /login");
        if self.linked {
            // The chat itself can mention any login or approval prompt.
            // Only a separate auth probe may change the login now.
            self.check_login |= sign_in;
        } else if sign_in || line.starts_with("Choose the text style") {
            report.login = Some(Login::SignInRequired);
        } else if matches!(
            line,
            "Trust this folder?"
                | "Do you trust the files in this folder?"
                | "Enable Remote Control?"
                | "Remote Control approval required"
        ) {
            report.login = Some(Login::ApprovalRequired);
        } else if line.starts_with("No conversation found with session ID") {
            self.missing_session = true;
        }
    }
}

// Read only fields on the linked /rc status row. A standalone line
// beginning with "Context:" or "Activity:" could be a user's message.
fn status(prefix: &[u8], report: &mut Report) {
    for line in String::from_utf8_lossy(prefix).split('·').map(str::trim) {
        if let Some(activity) = line
            .strip_prefix("Activity: ")
            .and_then(|a| a.parse::<OperatorActivity>().ok())
        {
            report.activity = Some(activity);
            if activity == OperatorActivity::Working {
                report.last_activity = Some(now());
            }
        } else if let Some(percent) = line
            .strip_prefix("Context: ")
            .and_then(|n| n.strip_suffix('%'))
            .and_then(|n| n.parse::<f64>().ok())
            .filter(|n| (0.0..=100.0).contains(n))
        {
            report.context_percent = Some(percent);
        }
    }
}
