//! The page's server: loopback only, and only for the page itself. Any website open in the
//! same browser can send a request here, and one that points its own name at 127.0.0.1 could
//! read the answer, so a request must name this server's address as its `Host`.

use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::Boards;
use crate::error::Error;
use crate::{Ctx, api, tokens};

const PAGE: &str = include_str!("page.html");

struct Server {
    /// The one `Host` answered: the address listened on.
    host: String,
    /// Held through a refresh, so two tabs take turns.
    boards: Mutex<Boards>,
}

/// Prints the address, then serves until it is stopped.
pub async fn serve(ctx: &Ctx) -> Result<(), Error> {
    // What no refresh could work without stops the command here instead.
    api::base()?;
    tokens::readable()?;
    let failed = |why| Error::io(Path::new("127.0.0.1"), why);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(failed)?;
    let server = Arc::new(Server {
        host: listener.local_addr().map_err(failed)?.to_string(),
        boards: Mutex::default(),
    });
    let url = format!("http://{}/", server.host);
    ctx.show(&serde_json::json!({"url": url}), || url.clone())?;
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            Some(ended) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = ended {
                    eprintln!("cm board: a connection: {error}");
                }
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted.map_err(failed)?;
                connections.spawn(connection(stream, server.clone()));
            }
        }
    }
}

async fn connection(stream: TcpStream, server: Arc<Server>) {
    let served = http1::Builder::new()
        .keep_alive(false)
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .serve_connection(
            TokioIo::new(stream),
            service_fn(move |request| answer(server.clone(), request)),
        )
        .await;
    // A browser opens connections it never uses and drops others, so this is no news.
    if let Err(error) = served {
        tracing::debug!(%error, "board page connection");
    }
}

async fn answer(
    server: Arc<Server>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let (status, kind, body) = route(&server, &request).await;
    let mut response = Response::new(Full::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    if status == StatusCode::METHOD_NOT_ALLOWED {
        headers.insert(header::ALLOW, HeaderValue::from_static("GET"));
    }
    Ok(response)
}

async fn route(server: &Server, request: &Request<Incoming>) -> (StatusCode, &'static str, Bytes) {
    const TEXT: &str = "text/plain; charset=utf-8";
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let own = hosts.next().is_some_and(|host| *host == server.host) && hosts.next().is_none();
    if !own {
        let refusal = "This answers only to its own address.\n";
        return (StatusCode::FORBIDDEN, TEXT, refusal.into());
    }
    if request.method() != Method::GET {
        let refusal = "This page is for reading.\n";
        return (StatusCode::METHOD_NOT_ALLOWED, TEXT, refusal.into());
    }
    match request.uri().path() {
        "/" => (StatusCode::OK, "text/html; charset=utf-8", PAGE.into()),
        "/board.json" => {
            let answer = server.boards.lock().await.refresh().await;
            match serde_json::to_vec(&answer) {
                Ok(json) => (StatusCode::OK, "application/json", json.into()),
                Err(error) => {
                    let why = format!("the answer does not encode: {error}\n");
                    (StatusCode::INTERNAL_SERVER_ERROR, TEXT, why.into())
                }
            }
        }
        _ => (StatusCode::NOT_FOUND, TEXT, "No such page.\n".into()),
    }
}
