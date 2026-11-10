use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use clap::{Parser, ValueEnum};
use optmem::{Error, OptMem, settings::AppSettings, storage::FileStorage};
use optmem_agent::{MemoryTools, ToolPolicy};
use optmem_mcp::OptMemServer;
use rmcp::{
    ServiceExt,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use tokio::net::TcpListener;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Transport {
    Stdio,
    Http,
}

#[derive(Parser)]
#[command(version, about = "OptMem MCP server over stdio or Streamable HTTP")]
struct Cli {
    /// User config file; defaults to $XDG_CONFIG_HOME/optmem/config.toml
    #[arg(long = "config", env = "OPTMEM_CONFIG")]
    config_file: Option<PathBuf>,
    /// Override storage_dir from the user config
    #[arg(long, env = "MEMORY_DIR")]
    memory_dir: Option<PathBuf>,
    /// Explicitly initialize the memory before serving (idempotent)
    #[arg(long)]
    init: bool,
    /// Allow reads only; refuse note appends and summary submissions
    #[arg(long, conflicts_with = "allow_forget")]
    read_only: bool,
    /// Expose the summary-repair tool (never deletes original memories)
    #[arg(long)]
    allow_forget: bool,
    /// stdio for a client that spawns this process, http for network clients
    #[arg(long, value_enum, default_value = "stdio")]
    transport: Transport,
    /// Address for --transport http; bind the Tailscale address to stay off other interfaces
    #[arg(long, default_value = "127.0.0.1:8787")]
    bind: SocketAddr,
    /// Extra Host header value the HTTP transport accepts, e.g. a MagicDNS name (repeatable)
    #[arg(long = "allowed-host")]
    allowed_hosts: Vec<String>,
    /// File holding the bearer token for --transport http; 0600, at least 16 bytes
    #[arg(long, env = "OPTMEM_MCP_TOKEN_FILE")]
    token_file: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("optmem-mcp: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(cli));
    // Tokio's blocking stdin reader cannot be cancelled while the client keeps
    // its pipe open. Bound shutdown so Ctrl-C can still terminate the process.
    runtime.shutdown_timeout(Duration::from_secs(1));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("optmem-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let tools = open_memory(&cli)?;
    match cli.transport {
        Transport::Stdio => serve_stdio(tools).await,
        Transport::Http => serve_http(cli, tools).await,
    }
}

fn open_memory(cli: &Cli) -> Result<MemoryTools<FileStorage>, Box<dyn std::error::Error>> {
    let settings = AppSettings::load(cli.config_file.clone())?;
    let path = settings.storage_dir(cli.memory_dir.as_deref())?;
    let storage = if cli.init {
        FileStorage::initialize(&path)?
    } else {
        FileStorage::open(&path).map_err(|error| match error {
            Error::MissingStore(_) => Error::Invalid(format!(
                "No memory at {}. Initialize it with memo init, or start this server with --init.",
                path.display()
            )),
            other => other,
        })?
    };
    let config = settings.memory_config(&path)?;
    if cli.init {
        settings.initialize(&path, &config)?;
    }
    let memory = Arc::new(OptMem::with_config(storage, config)?);
    let policy = if cli.read_only {
        ToolPolicy::read_only()
    } else {
        ToolPolicy {
            allow_notes: true,
            allow_forget: cli.allow_forget,
        }
    };
    Ok(MemoryTools::new(memory).with_policy(policy))
}

async fn serve_stdio(tools: MemoryTools<FileStorage>) -> Result<(), Box<dyn std::error::Error>> {
    let service = OptMemServer::new(tools).serve(stdio()).await?;
    let cancellation = service.cancellation_token();
    tokio::select! {
        result = service.waiting() => { result?; },
        result = tokio::signal::ctrl_c() => {
            result?;
            cancellation.cancel();
        },
    }
    Ok(())
}

async fn serve_http(
    cli: Cli,
    tools: MemoryTools<FileStorage>,
) -> Result<(), Box<dyn std::error::Error>> {
    let token = load_token(cli.token_file.as_deref())?;
    let port = cli.bind.port();
    let mut hosts = vec![
        cli.bind.to_string(),
        format!("localhost:{port}"),
        format!("127.0.0.1:{port}"),
    ];
    hosts.extend(cli.allowed_hosts.iter().cloned());
    let config = StreamableHttpServerConfig::default().with_allowed_hosts(hosts);
    let service = StreamableHttpService::new(
        move || Ok(OptMemServer::new(tools.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let auth_required = token.is_some();
    let auth = AuthState { token };
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .fallback_service(service)
        .layer(middleware::from_fn_with_state(auth.clone(), require_bearer))
        .with_state(auth);

    let listener = TcpListener::bind(cli.bind).await?;
    eprintln!(
        "optmem-mcp: serving http://{}/mcp (bearer token {})",
        cli.bind,
        if auth_required {
            "required"
        } else {
            "not configured"
        }
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

fn load_token(path: Option<&Path>) -> Result<Option<Arc<str>>, Box<dyn std::error::Error>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let raw = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read token file {}: {error}", path.display()))?;
    let token = raw.trim();
    if token.len() < 16 {
        return Err(format!(
            "token in {} is shorter than 16 bytes; generate one with openssl rand -hex 32",
            path.display()
        )
        .into());
    }
    Ok(Some(Arc::from(token)))
}

#[derive(Clone)]
struct AuthState {
    token: Option<Arc<str>>,
}

async fn require_bearer(State(state): State<AuthState>, request: Request, next: Next) -> Response {
    if request.uri().path() == "/healthz" {
        return next.run(request).await;
    }
    if let Some(expected) = &state.token {
        let presented = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        if !presented.is_some_and(|given| constant_time_eq(given.as_bytes(), expected.as_bytes())) {
            return (StatusCode::UNAUTHORIZED, "missing or invalid bearer token").into_response();
        }
    }
    next.run(request).await
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
