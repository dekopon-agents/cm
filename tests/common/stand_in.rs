//! A stand-in for the API inside the test: it answers with the shapes the vendored
//! document gives, and keeps every request it was sent.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

pub struct StandIn {
    pub url: String,
    pub seen: Arc<Mutex<Vec<Request>>>,
}

pub enum Reply<B> {
    Answer(u16, B),
    Redirect(u16, String),
    Disconnect,
    Stop,
}

impl<B> From<(u16, B)> for Reply<B> {
    fn from((status, body): (u16, B)) -> Self {
        Self::Answer(status, body)
    }
}

impl StandIn {
    /// Serves on 127.0.0.1:0, answering each request with `answer`.
    pub fn start<B: Into<Vec<u8>>>(
        answer: impl Fn(&Request, usize) -> (u16, B) + Send + 'static,
    ) -> Self {
        Self::start_with(move |req, n| answer(req, n).into())
    }

    pub fn start_with<B: Into<Vec<u8>>>(
        answer: impl Fn(&Request, usize) -> Reply<B> + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() || first.is_empty() {
                    continue;
                }
                let mut parts = first.split_whitespace();
                let (method, path) = (
                    parts.next().unwrap_or("").to_owned(),
                    parts.next().unwrap_or("").to_owned(),
                );
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.push((k.trim().to_owned(), v.trim().to_owned()));
                    }
                }
                let length = headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request = Request {
                    method,
                    path,
                    headers,
                    body,
                };
                let n = kept.lock().unwrap().len();
                kept.lock().unwrap().push(request.clone());
                let (status, body, extra) = match answer(&request, n) {
                    Reply::Answer(status, body) => (status, body.into(), String::new()),
                    Reply::Redirect(status, to) => {
                        (status, Vec::new(), format!("location: {to}\r\n"))
                    }
                    Reply::Disconnect => continue,
                    Reply::Stop => return,
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\n{extra}content-type: application/json; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Self { url, seen }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }
}

pub fn problem(code: &str, sentence: &str) -> String {
    serde_json::json!({"code": code, "sentence": sentence}).to_string()
}

pub const HEALTH: &str = r#"{"version":"0.1.0","schema":1,"min_client":"0.20.0"}"#;
