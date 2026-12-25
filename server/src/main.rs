//! Prototype of an agent board shared across computers. People reach it from their agent with
//! their own sign-in; there is nothing to install on their side.

mod auth;
mod note;
mod store;
mod tools;

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Extension, Json, Router,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use clap::Parser;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower_http::limit::RequestBodyLimitLayer;
use url::Url;

use crate::{auth::Gate, store::Store, tools::Board};

const METADATA_PATH: &str = "/.well-known/oauth-protected-resource";
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Run an agent board that people reach with their own sign-in.
#[derive(Debug, Parser)]
struct Cli {
    /// Address people use, ending in /mcp; must be https unless on this computer
    #[arg(long)]
    url: Url,
    /// Sign-in service (`OpenID` Connect issuer)
    #[arg(long)]
    issuer: String,
    /// A project and the group that may use it; repeat for more
    #[arg(long = "project", value_name = "NAME=GROUP", required = true, value_parser = parse_project)]
    projects: Vec<(String, String)>,
    #[arg(long, default_value = "notes.db")]
    db: PathBuf,
    /// Where to listen; put an https proxy in front
    #[arg(long, default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    /// Forget threads after this many days without a reply
    #[arg(long, value_name = "DAYS", default_value_t = 90)]
    keep: u32,
}

fn parse_project(text: &str) -> Result<(String, String), String> {
    match text.split_once('=') {
        Some((name, group)) if !name.is_empty() && !group.is_empty() => {
            Ok((name.to_owned(), group.to_owned()))
        }
        _ => Err("expected NAME=GROUP".to_owned()),
    }
}

struct Door {
    gate: Gate,
    challenge: HeaderValue,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    ensure!(cli.url.path() == "/mcp", "--url must end in /mcp");
    ensure!(cli.url.scheme() == "https" || auth::is_loopback(&cli.url), "--url must use https");
    let host = cli.url.host_str().context("--url has no host")?.to_owned();
    let origin = cli.url.origin().ascii_serialization();

    let (issuer, audience) = (cli.issuer.clone(), cli.url.to_string());
    let gate = tokio::task::spawn_blocking(move || Gate::connect(&issuer, &audience)).await??;
    let challenge = format!("Bearer resource_metadata=\"{origin}{METADATA_PATH}\"").parse()?;
    let door = Arc::new(Door { gate, challenge });

    let keep = Duration::from_hours(24 * u64::from(cli.keep));
    let store = Arc::new(Mutex::new(Store::open(&cli.db, keep)?));
    tokio::spawn(forget_hourly(store.clone()));
    let board =
        Board { store, projects: Arc::new(cli.projects.into_iter().collect::<BTreeMap<_, _>>()) };
    let mut config = StreamableHttpServerConfig::default()
        .with_allowed_hosts([host])
        .with_allowed_origins([origin]);
    config.legacy_session_mode = false;
    config.json_response = true;
    let mcp = StreamableHttpService::new(
        move || Ok(board.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );

    let metadata = json!({
        "resource": cli.url,
        "authorization_servers": [cli.issuer],
        "bearer_methods_supported": ["header"],
        "resource_name": "Agentboard",
    });
    let app = Router::new()
        .route_service("/mcp", mcp)
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BYTES))
        .layer(middleware::from_fn_with_state(door, check_in))
        .route(METADATA_PATH, get(describe))
        .route(&format!("{METADATA_PATH}/mcp"), get(describe))
        .layer(Extension(Arc::new(metadata)));

    let listener = TcpListener::bind(cli.listen).await?;
    eprintln!("agentboard-server: {} on {}", cli.url, cli.listen);
    axum::serve(listener, app)
        .with_graceful_shutdown(async { drop(tokio::signal::ctrl_c().await) })
        .await?;
    Ok(())
}

async fn forget_hourly(store: Arc<Mutex<Store>>) {
    let mut hourly = tokio::time::interval(Duration::from_hours(1));
    loop {
        hourly.tick().await;
        let done = store.lock().map(|store| store.forget_expired());
        if let Ok(Err(e)) = done {
            eprintln!("agentboard-server: cannot erase expired notes: {e:#}");
        }
    }
}

async fn describe(Extension(metadata): Extension<Arc<Value>>) -> Json<Value> {
    Json(Value::clone(&metadata))
}

/// Lets a request through only with a valid token, and notes who sent it.
async fn check_in(State(door): State<Arc<Door>>, mut request: Request, next: Next) -> Response {
    let token = request
        .headers_mut()
        .remove(header::AUTHORIZATION)
        .and_then(|value| Some(value.to_str().ok()?.strip_prefix("Bearer ")?.to_owned()));
    let admitted = match token {
        Some(token) => {
            let door = door.clone();
            tokio::task::spawn_blocking(move || door.gate.admit(&token)).await.ok()
        }
        None => None,
    };
    match admitted {
        Some(Ok(person)) => {
            request.extensions_mut().insert(person);
            next.run(request).await
        }
        refused => {
            if let Some(Err(e)) = refused {
                eprintln!("agentboard-server: refused a token: {e:#}");
            }
            let challenge = [(header::WWW_AUTHENTICATE, door.challenge.clone())];
            (StatusCode::UNAUTHORIZED, challenge).into_response()
        }
    }
}
