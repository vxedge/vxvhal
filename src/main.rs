use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, parser::ValueSource};
use clap_complete::{Shell, generate};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;

use vxvhal::mapping::Mapping;
use vxvhal::pb::vhal::vehicle_server_server::VehicleServerServer;
use vxvhal::server::Vhal;
use vxvhal::signals::Signals;

/// Serve Android Automotive's gRPC Vehicle HAL from VSS signals in an Eclipse Kuksa databroker.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Print a JSON readiness event on stdout; diagnostics remain on stderr.
    #[arg(long)]
    json: bool,
    /// Address to serve the VehicleServer on.
    #[arg(
        long,
        env = "KUKSA_ANDROID_VHAL_LISTEN",
        default_value = "0.0.0.0:9300"
    )]
    listen: std::net::SocketAddr,
    /// The Kuksa databroker (kuksa.val.v2).
    #[arg(
        long,
        env = "KUKSA_ANDROID_VHAL_DATABROKER",
        default_value = "http://127.0.0.1:55555"
    )]
    databroker: String,
    /// PEM CA certificate for the Databroker HTTPS endpoint.
    #[arg(long, env = "KUKSA_ANDROID_VHAL_DATABROKER_CA")]
    databroker_ca: Option<PathBuf>,
    /// File containing the Databroker JWT bearer token.
    #[arg(long, env = "KUKSA_ANDROID_VHAL_DATABROKER_TOKEN_FILE")]
    databroker_token_file: Option<PathBuf>,
    /// The VSS-to-AAOS mapping table.
    #[arg(
        long,
        env = "KUKSA_ANDROID_VHAL_MAPPING",
        default_value = "mappings/default.yaml"
    )]
    mapping: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Generate a shell completion script on stdout.
    Completions { shell: Shell },
    /// Generate the manual page in roff format on stdout.
    Man,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let matches = Args::command().get_matches();
    let mut args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    // CLI flags and the new environment variables take precedence over legacy variables.
    let fallback = |id: &str, legacy: &str| {
        if matches
            .value_source(id)
            .is_none_or(|source| source == ValueSource::DefaultValue)
        {
            std::env::var_os(legacy)
        } else {
            None
        }
    };
    if let Some(value) = fallback("listen", "VXVHAL_LISTEN") {
        args.listen = value.to_string_lossy().parse().unwrap_or_else(|error| {
            clap::Error::raw(
                clap::error::ErrorKind::ValueValidation,
                format!("invalid VXVHAL_LISTEN: {error}"),
            )
            .exit()
        });
    }
    if let Some(value) = fallback("databroker", "VXVHAL_DATABROKER") {
        args.databroker = value.into_string().unwrap_or_else(|_| {
            clap::Error::raw(
                clap::error::ErrorKind::InvalidUtf8,
                "invalid VXVHAL_DATABROKER",
            )
            .exit()
        });
    }
    if let Some(value) = fallback("databroker_ca", "VXVHAL_DATABROKER_CA") {
        args.databroker_ca = Some(value.into());
    }
    if let Some(value) = fallback("databroker_token_file", "VXVHAL_DATABROKER_TOKEN_FILE") {
        args.databroker_token_file = Some(value.into());
    }
    if let Some(value) = fallback("mapping", "VXVHAL_MAPPING") {
        args.mapping = value.into();
    }
    if let Err(error) = run(args).await {
        eprintln!("vxvhal: {error}");
        return std::process::ExitCode::from(3);
    }
    std::process::ExitCode::SUCCESS
}

async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(command) = args.command {
        match command {
            Command::Completions { shell } => {
                generate(
                    shell,
                    &mut Args::command(),
                    "vxvhal",
                    &mut std::io::stdout(),
                );
            }
            Command::Man => clap_mangen::Man::new(Args::command()).render(&mut std::io::stdout())?,
        }
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let mapping = Mapping::load(&args.mapping)?;
    let ca = args
        .databroker_ca
        .as_ref()
        .map(std::fs::read)
        .transpose()
        .map_err(|error| format!("cannot read Databroker CA certificate: {error}"))?;
    let signals = Signals::with_credentials(
        &args.databroker,
        &mapping.properties,
        ca,
        args.databroker_token_file,
    )?;
    let listener = TcpListener::bind(args.listen).await?;
    let listen = listener.local_addr()?;
    tokio::spawn(signals.clone().run());
    tracing::info!(
        listen = %listen,
        databroker = %args.databroker,
        properties = mapping.properties.len(),
        "vxvhal serving"
    );
    if args.json {
        println!(
            "{}",
            serde_json::json!({"event": "listening", "listen": listen.to_string()})
        );
    }
    let stop = Arc::new(Notify::new());
    let server = Server::builder()
        .add_service(VehicleServerServer::new(Vhal::new(
            mapping.index(),
            signals,
        )))
        .serve_with_incoming_shutdown(TcpListenerStream::new(listener), {
            let stop = stop.clone();
            async move { stop.notified().await }
        });
    tokio::pin!(server);
    tokio::select! {
        served = &mut server => return served.map_err(Into::into),
        () = stopped() => {}
    }
    // Stop accepting, then give open calls a moment: CarService holds its property stream open for
    // as long as the guest runs, so a graceful shutdown alone would wait for the guest.
    tracing::info!("vxvhal stopping");
    stop.notify_one();
    match tokio::time::timeout(DRAIN, server).await {
        Ok(served) => served.map_err(Into::into),
        Err(_) => Ok(()),
    }
}

/// How long open calls may take to finish once vxvhal is asked to stop.
const DRAIN: Duration = Duration::from_secs(2);

/// Resolves on SIGINT or SIGTERM. A container runtime stops its entrypoint with SIGTERM, and as
/// PID 1 vxvhal gets no default action for it, so it must handle it to stop at all.
async fn stopped() {
    let mut term = signal(SignalKind::terminate()).expect("install the SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}
