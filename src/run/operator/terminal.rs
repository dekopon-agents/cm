//! Consume a bounded terminal line in memory. Only the Remote Control
//! indicator (OSC 8 on /rc) can supply a link. A URL in ordinary text
//! could be part of a previous conversation.
use super::{Login, Report};
use crate::api::types::OperatorActivity;
use crate::tokens::now;

pub(super) fn valid_link(url: &str) -> bool {
    url.strip_prefix("https://claude.ai/code/session_")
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
}

impl Screen {
    pub(super) fn observe(&mut self, bytes: &[u8], report: &mut Report) {
        for &b in bytes {
            match &mut self.escape {
                Escape::Text => match b {
                    27 => self.escape = Escape::Esc,
                    b'\r' | b'\n' => self.finish(report),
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
                        if url.is_empty()
                            && let Some((link, start)) = self.hyperlink.take()
                            && self.line.get(start..).map(<[u8]>::trim_ascii) == Some(b"/rc")
                        {
                            report.link = Some(link);
                            report.login = Some(Login::Ready);
                        }
                        self.hyperlink = valid_link(url).then(|| (url.to_owned(), self.line.len()));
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
        let line = String::from_utf8_lossy(&self.line);
        let line = line.trim();
        if [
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
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        {
            report.link = None;
        } else if line.starts_with("Select login method")
            || line.starts_with("Not logged in")
            || line.starts_with("Choose the text style")
            || line.starts_with("Please run /login")
        {
            report.login = Some(Login::SignInRequired);
            report.link = None;
        } else if line.contains("trust the files in this folder")
            || line.contains("trust this folder")
            || line.starts_with("Enable Remote Control?")
            || line.starts_with("Remote Control approval required")
        {
            report.login = Some(Login::ApprovalRequired);
            report.link = None;
        } else if let Some(activity) = line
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
        self.line.clear();
        self.hyperlink = None;
    }
}
