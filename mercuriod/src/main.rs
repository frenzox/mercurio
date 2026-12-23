//! Mercuriod - MQTT broker daemon

use std::future::Future;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use mercurio_server::acl::AclFile;
use mercurio_server::admin::AdminExtension;
use mercurio_server::auth::{ScramAuth, ScramCredentialStore};
use mercurio_server::error::ServerError;
use mercurio_server::plugin::Plugin;
use mercurio_server::server::{
    AddressRange, AuthConfig as ServerAuthConfig, ConnectPolicy, Limits, ListenerConfig,
    LocalConnector, Redirect, Server, ServerBuilder, ServerConfig, Socket, Transport,
};
use mercurio_server::tls::Tls;
use mercurio_storage::{
    memory::MemoryStore,
    postgres::{DatabaseLock, PostgresStore},
    sqlite::SqliteStore,
    MqttStore,
};
use tokio::{net::TcpListener, signal};
use tracing::{error, info};

#[cfg(target_os = "linux")]
mod admin_socket;
mod bridge;
mod commands;
mod config;
mod credentials;
mod dynsec;
mod http_auth;
mod jwt_auth;
mod logging;
mod notify;
mod password_file;
mod reload;
#[cfg(unix)]
mod syslog;
#[cfg(feature = "wasm")]
mod wasm;

use bridge::Bridge;
use config::{Config, StorageConfig};
use credentials::HashedCredentialValidator;
use dynsec::DynamicSecurity;
use http_auth::HttpAuth;
use jwt_auth::JwtAuth;
use reload::{Reload, Reloadable};

const DEFAULT_CONFIG: &str = "/etc/mercurio/config.toml";

#[derive(Parser, Debug)]
#[command(name = "mercuriod")]
#[command(about = "Mercurio MQTT broker daemon")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Path to configuration file
    #[arg(short = 'c', long, default_value = DEFAULT_CONFIG)]
    config: PathBuf,

    /// Check the configuration, the files it names and the plugins, then
    /// exit, without listening or opening storage
    #[arg(long)]
    check: bool,

    /// Override listen address (e.g., 0.0.0.0:1883)
    #[arg(short = 'l', long)]
    listen: Option<String>,

    /// Enable verbose output
    #[arg(short = 'v', long)]
    verbose: bool,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Manage password file credentials
    Passwd {
        /// Path to the password file
        #[arg(short = 'f', long)]
        file: String,

        /// Username to add or update
        #[arg(short = 'u', long)]
        username: String,

        /// Delete the user instead of adding/updating
        #[arg(short = 'd', long)]
        delete: bool,
    },
    /// Create a dynamic security file with an administrator
    DynsecInit {
        /// Path of the file to create
        #[arg(short = 'f', long)]
        file: String,

        /// User name of the administrator
        #[arg(short = 'u', long, default_value = "admin")]
        username: String,
    },
    /// Create a dynamic security file from mosquitto's dynamic-security.json
    DynsecImport {
        /// The file of mosquitto's dynamic security plugin
        mosquitto: String,
        /// Path of the file to create
        file: String,
    },
}

fn main() -> ExitCode {
    // glibc gives each thread that allocates an arena of its own and keeps
    // the memory freed there, so under load the broker's memory grew by
    // tens of megabytes and stayed; two arenas keep it flat, with no
    // measurable cost in throughput. Set before the runtime starts threads.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: called before any other thread exists
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| -> Box<dyn std::error::Error> {
            format!("Failed to start the async runtime: {e}").into()
        })
        .and_then(|runtime| runtime.block_on(run()));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    // The HTTP auth client uses the process default provider
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    match cli.command {
        Some(Commands::Passwd {
            file,
            username,
            delete,
        }) => {
            if delete {
                delete_user(&file, &username)?;
            } else {
                add_or_update_user(&file, &username)?;
            }
            return Ok(());
        }
        Some(Commands::DynsecInit { file, username }) => {
            let password = prompt_new_password(&username)?;
            DynamicSecurity::init(&file, &username, &password)?;
            eprintln!("Created `{}` with administrator `{}`", file, username);
            return Ok(());
        }
        Some(Commands::DynsecImport { mosquitto, file }) => {
            for note in DynamicSecurity::import(&mosquitto, &file)? {
                eprintln!("Not imported: {note}");
            }
            eprintln!("Created `{file}` from `{mosquitto}`");
            return Ok(());
        }
        None => {}
    }

    // Before any wait, as SIGHUP's default action ends the process. Signals
    // that come before the broker serves wait here and cause one reload
    // once it does.
    #[cfg(unix)]
    let hangup = signal::unix::signal(signal::unix::SignalKind::hangup())?;

    let config = if cli.config.exists() {
        Config::from_file(&cli.config)?
    } else if cli.config.to_str() == Some(DEFAULT_CONFIG) {
        Config::default()
    } else {
        return Err(format!("Config file not found: {}", cli.config.display()).into());
    };

    if cli.check {
        // Warnings only, on standard error, leaving the configured log file
        // or syslog alone
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter("warn")
            .init();
        // Nothing serves it, so plugins publishing at load get an error
        let (unserved, _) = LocalConnector::new();
        prepare(&config, &unserved, false).await?;
        println!("{}: the configuration is valid", cli.config.display());
        return Ok(());
    }

    let log_level = logging::init(&config.logging, cli.verbose)?;
    // Now, before parts of the configuration are moved out
    let shown_config = serde_json::to_value(&config)
        .inspect_err(|e| tracing::warn!("getConfig will be unavailable: {}", e))
        .ok();

    // Before the plugins load, as they publish through it
    let (connector, local_listener) = LocalConnector::new();
    let Prepared {
        limits,
        policy,
        tls: tls_config,
        auth: auth_config,
        plugins,
        dynsec,
        jwt,
        listeners: prepared_listeners,
        mut reloadable,
        bridges,
    } = prepare(&config, &connector, true).await?;

    // Determine listen address (CLI overrides config)
    let interface = config.server.bind_interface.as_deref();
    let listen_addr = cli
        .listen
        .unwrap_or_else(|| address(&config.server.host, config.server.port));

    // Before binding, so a standby doesn't accept connections it can't serve
    let (postgres, database_lock) = match &config.storage {
        StorageConfig::Postgres { url, standby, .. } => {
            info!("Using PostgreSQL storage");
            let options = config
                .storage
                .postgres_options()?
                .expect("the backend is postgres");
            let held = match PostgresStore::connect_exclusive(url, &options, false).await? {
                Some(held) => held,
                None if *standby => {
                    info!("Another broker is using the database; standing by to take over");
                    notify::notify("STATUS=Standing by: another broker is using the database");
                    let held = PostgresStore::connect_exclusive(url, &options, true)
                        .await?
                        .expect("waiting returns once the database is taken");
                    info!("Took over the database");
                    notify::notify("STATUS=Took over the database, starting");
                    held
                }
                None => {
                    return Err("Another broker is using the database; set \
                         `standby = true` in [storage] to stand by for it"
                        .into());
                }
            };
            let (store, lock) = held;
            (Some(store), Some(lock))
        }
        _ => (None, None),
    };
    // Listened for from now on, before the service manager is told the
    // broker is ready and may stop it; a standby still waiting is stopped
    // by SIGTERM's default action
    #[cfg(unix)]
    let terminate = signal::unix::signal(signal::unix::SignalKind::terminate())?;
    let stop = shutdown_signal(
        #[cfg(unix)]
        terminate,
    );
    let shutdown = async {
        match &database_lock {
            Some(lock) => tokio::select! {
                _ = stop => {}
                _ = lock.lost() => error!("Lost hold of the database; stopping, since a standby may take over"),
            },
            None => stop.await,
        }
        notify::notify("STOPPING=1");
    };

    info!("Starting Mercurio MQTT broker on {}", listen_addr);

    let listener = bind_tcp(&listen_addr, interface).await?;
    let bound_addr = listener
        .local_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| listen_addr.clone());

    let websocket_listener = match config.server.websocket_port {
        Some(port) => {
            let websocket_addr = address(&config.server.host, port);
            let websocket_listener = bind_tcp(&websocket_addr, interface).await?;
            let bound_websocket_addr = websocket_listener
                .local_addr()
                .map(|addr| addr.to_string())
                .unwrap_or(websocket_addr);
            info!("Serving MQTT over WebSocket on {}", bound_websocket_addr);
            Some(websocket_listener)
        }
        None => None,
    };

    info!("Mercurio MQTT broker listening on {}", bound_addr);

    let mut main = ListenerConfig::new(listener, Transport::Mqtt);
    main.tls = tls_config.clone();
    let mut listeners = vec![main];
    // The WebSocket listener shares the main listener's TLS settings
    if let Some(listener) = websocket_listener {
        let mut value = ListenerConfig::new(listener, Transport::WebSocket);
        value.tls = tls_config;
        value.http_dir = config.server.http_dir.clone().map(Into::into);
        listeners.push(value);
    }
    #[cfg(target_os = "linux")]
    let mut socket_guards: Vec<admin_socket::SocketGuard> = Vec::new();
    for (extra, prepared) in config.listeners.iter().zip(prepared_listeners) {
        let (listener, addr, guard) = bind_listener(extra).await?;
        #[cfg(target_os = "linux")]
        if let Some(guard) = guard {
            socket_guards.push(guard);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = guard;
        info!(
            "Serving {:?}{} on {}",
            extra.protocol,
            if extra.tls.enabled { " with TLS" } else { "" },
            addr
        );
        let mut value = ListenerConfig::new(listener, extra.protocol.into());
        value.tls = prepared.tls;
        value.proxy_protocol = extra.proxy_protocol;
        value.proxy_from = prepared.proxy_from;
        value.mount_point = extra.mount_point.clone();
        value.max_connections = extra.max_connections;
        value.max_connection_rate = config::rate(
            "max_connection_rate",
            extra.max_connection_rate,
            extra.connection_rate_burst,
        )?;
        value.max_packet_size = extra.max_packet_size;
        value.max_connect_packet_size = extra.max_connect_packet_size;
        value.max_keepalive = extra.max_keepalive;
        value.connect_timeout = extra.connect_timeout.map(Duration::from_secs);
        value.use_username_as_clientid = extra.use_username_as_clientid;
        value.http_dir = extra.http_dir.clone().map(Into::into);
        value.health = extra.health;
        value.metrics = extra.metrics;
        value.allowed_origins = extra.allowed_origins.clone();
        value.auth = prepared.auth;
        value.plugins = prepared.plugins;
        listeners.push(value);
    }

    #[cfg(target_os = "linux")]
    let _admin =
        admin_socket::open(&config.admin.clone().unwrap_or_default())?.map(|(listener, socket)| {
            reloadable.push(socket.reloader());
            listeners.push(listener);
            socket
        });
    #[cfg(not(target_os = "linux"))]
    if config
        .admin
        .as_ref()
        .is_some_and(|admin| !admin.socket.is_empty())
    {
        tracing::warn!("Ignoring [admin]: the admin socket needs Linux");
    }

    let bridges = config
        .bridges
        .iter()
        .zip(bridges)
        .map(|(config, bridge)| {
            info!("Starting bridge {}", config.name);
            bridge::spawn(bridge)
        })
        .collect();

    let reloadable: Arc<[Arc<dyn Reload>]> = reloadable.into();
    let commands = Arc::new(
        commands::DaemonCommands::new(log_level)
            .with_reload(Arc::clone(&reloadable))
            .with_config(shown_config)
            .with_bridges(bridges),
    );

    let extension: Arc<dyn AdminExtension> = commands.clone();
    let builder = Server::builder()
        .listeners(listeners)
        .local_listener(local_listener)
        .config(
            ServerConfig::default()
                .with_auth(auth_config)
                .with_plugins(plugins)
                .with_limits(limits)
                .with_policy(policy)
                .with_admin_extension(extension)
                .with_sys_interval(
                    (config.server.sys_interval > 0)
                        .then(|| Duration::from_secs(config.server.sys_interval)),
                )
                .with_plugin_timeout(config.server.plugin_timeout())
                .with_plugin_tick_interval(config.server.plugin_tick_interval())
                .with_share_strategy(config.server.share_strategy())
                .with_share_redelivery(config.server.share_redelivery()),
        );
    #[cfg(unix)]
    tokio::spawn(reload_on_sighup(hangup, reloadable));

    let result = match config.storage {
        StorageConfig::Memory {} => {
            let storage = Arc::new(MemoryStore::new());
            serve(builder.storage(storage), &commands, dynsec, jwt, shutdown).await
        }
        StorageConfig::Sqlite { path } => {
            info!("Using SQLite storage at {}", path);
            let storage = Arc::new(SqliteStore::new(&path)?);
            serve(builder.storage(storage), &commands, dynsec, jwt, shutdown).await
        }
        StorageConfig::Postgres { .. } => {
            let storage = Arc::new(postgres.expect("opened before binding"));
            serve(builder.storage(storage), &commands, dynsec, jwt, shutdown).await
        }
    };
    #[cfg(target_os = "linux")]
    drop(socket_guards);
    #[cfg(target_os = "linux")]
    drop(_admin);

    // Return an error rather than calling std::process::exit so destructors run cleanly
    if let Err(e) = result {
        error!("Failed to start the broker: {}", e);
        return Err(format!("Failed to start the broker: {e}").into());
    }

    if database_lock.as_ref().is_some_and(DatabaseLock::is_lost) {
        return Err("Lost hold of the PostgreSQL database lock".into());
    }

    info!("Mercurio MQTT broker stopped");

    Ok(())
}

/// What a start sets up from the configuration before it binds a listener
/// or opens storage, all that `--check` checks.
struct Prepared {
    limits: Limits,
    policy: ConnectPolicy,
    tls: Option<Tls>,
    auth: ServerAuthConfig,
    plugins: Vec<Arc<dyn Plugin>>,
    dynsec: Option<Arc<DynamicSecurity>>,
    /// Of `[auth]` and of every listener, which need the broker's `Admin`
    jwt: Vec<Arc<JwtAuth>>,
    /// In the order of `[[listeners]]`
    listeners: Vec<PreparedListener>,
    reloadable: Vec<Arc<dyn Reload>>,
    /// In the order of `[[bridges]]`
    bridges: Vec<Bridge>,
}

struct PreparedListener {
    tls: Option<Tls>,
    proxy_from: Vec<AddressRange>,
    auth: Option<ServerAuthConfig>,
    plugins: Option<Vec<Arc<dyn Plugin>>>,
}

/// Checks the settings a start needs, loads the files of `[auth]` and of
/// every listener, the TLS certificates and keys, and the WebAssembly
/// plugins, and sets the bridges up, binding nothing, connecting nowhere
/// and leaving storage alone. Plugins and bridges reach the broker through
/// `broker`.
async fn prepare(
    config: &Config,
    broker: &LocalConnector,
    create_files: bool,
) -> Result<Prepared, Box<dyn std::error::Error>> {
    let limits = config.server.limits()?;
    let mut policy = ConnectPolicy::default();
    policy.response_information = config.server.response_information.clone();
    policy.redirect = config
        .server
        .redirect
        .clone()
        .map(|r| Redirect::new(r.server_reference, r.permanent));
    policy.require_client_id = !config.server.allow_zero_length_clientid;
    policy.auto_id_prefix = config.server.auto_id_prefix.clone();
    policy.client_id_prefixes = config.server.clientid_prefixes.clone();
    config.storage.postgres_options()?;

    let mut reloadable: Vec<Arc<dyn Reload>> = Vec::new();
    let tls = build_tls(&config.server.tls, &mut reloadable)?;
    let mut jwt = Vec::new();
    let (auth, builtins, dynsec) =
        build_auth(&config.auth, &mut reloadable, &mut jwt, true, create_files)?;
    let wasm = load_plugins(
        &config.plugins,
        config.server.plugin_timeout(),
        broker,
        &mut reloadable,
    )
    .await?;
    // Listeners naming plugins share these copies of `[auth]`'s built-ins
    // and of the plugins with the broker's chain
    let chain = |builtins: &[Arc<dyn Plugin>], names: Option<&[String]>| {
        let named = wasm
            .iter()
            .filter(|(name, _)| names.is_none_or(|names| names.contains(name)))
            .map(|(_, plugin)| Arc::clone(plugin));
        builtins.iter().cloned().chain(named).collect::<Vec<_>>()
    };
    let mut listeners = Vec::new();
    for extra in &config.listeners {
        if extra.port.is_some() == extra.path.is_some() {
            return Err("Each [[listeners]] entry needs either `port` or `path`".into());
        }
        config::rate(
            "max_connection_rate",
            extra.max_connection_rate,
            extra.connection_rate_burst,
        )?;
        if extra.max_connect_packet_size == Some(0) {
            return Err("A listener's max_connect_packet_size must be at least 1".into());
        }
        let names = extra.plugins.as_deref();
        let (auth, plugins) = match &extra.auth {
            Some(auth) => {
                let (auth, plugins, _) =
                    build_auth(auth, &mut reloadable, &mut jwt, false, create_files)?;
                (Some(auth), Some(chain(&plugins, names)))
            }
            None => (None, names.map(|_| chain(&builtins, names))),
        };
        listeners.push(PreparedListener {
            tls: build_tls(&extra.tls, &mut reloadable)?,
            proxy_from: extra
                .proxy_from
                .iter()
                .map(|range| range.parse())
                .collect::<Result<_, _>>()?,
            auth,
            plugins,
        });
    }
    let bridges = config
        .bridges
        .iter()
        .map(|bridge| bridge::prepare(bridge, broker.clone()))
        .collect::<Result<_, _>>()?;
    Ok(Prepared {
        limits,
        policy,
        tls,
        auth,
        plugins: chain(&builtins, None),
        dynsec,
        jwt,
        listeners,
        reloadable,
        bridges,
    })
}

/// The TLS settings of `config`, with its certificate, key, CA and CRL
/// files loaded, and added to `reloadable`.
fn build_tls(
    config: &config::TlsServerConfig,
    reloadable: &mut Vec<Arc<dyn Reload>>,
) -> Result<Option<Tls>, String> {
    let Some(files) = config.build()? else {
        return Ok(None);
    };
    let tls = Tls::new(files).map_err(|e| e.to_string())?;
    reloadable.push(Arc::new(tls.clone()));
    Ok(Some(tls))
}

/// Sets the broker up, hands its `Admin` to the daemon's commands, to
/// dynamic security and to JWT authentication, and serves until `shutdown`.
async fn serve<St: MqttStore + 'static>(
    builder: ServerBuilder<St>,
    commands: &commands::DaemonCommands,
    dynsec: Option<Arc<DynamicSecurity>>,
    jwt: Vec<Arc<JwtAuth>>,
    shutdown: impl Future,
) -> Result<(), ServerError> {
    let server = builder.build().await?;
    commands.set_admin(server.admin());
    if let Some(dynsec) = dynsec {
        dynsec.set_admin(server.admin());
    }
    for jwt in jwt {
        jwt.set_admin(server.admin());
    }
    // The listeners are bound and the sessions restored: from here on,
    // connections are served
    notify::notify("READY=1\nSTATUS=Serving");
    server.run(shutdown).await
}

/// `host:port`, with an IPv6 host in brackets.
fn address(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Listens on `addr`, only through `interface` when given.
async fn bind_tcp(addr: &str, interface: Option<&str>) -> Result<TcpListener, String> {
    let failed = |e: std::io::Error| format!("Failed to listen on {}: {}", addr, e);
    let Some(interface) = interface else {
        return TcpListener::bind(addr).await.map_err(failed);
    };
    let socket_addr = tokio::net::lookup_host(addr)
        .await
        .map_err(failed)?
        .next()
        .ok_or_else(|| format!("{addr} resolves to no address"))?;
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(socket_addr),
        socket2::Type::STREAM,
        None,
    )
    .map_err(failed)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    socket
        .bind_device(Some(interface.as_bytes()))
        .map_err(|e| format!("Failed to bind to interface {}: {}", interface, e))?;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    return Err(format!(
        "bind_interface {interface} is only supported on Linux"
    ));
    socket.set_reuse_address(true).map_err(failed)?;
    socket.set_nonblocking(true).map_err(failed)?;
    socket.bind(&socket_addr.into()).map_err(failed)?;
    socket.listen(1024).map_err(failed)?;
    TcpListener::from_std(socket.into()).map_err(failed)
}

/// Binds an extra listener, returning it with its address for logs and an
/// optional Unix socket cleanup guard.
#[cfg(target_os = "linux")]
type ListenerGuard = Option<admin_socket::SocketGuard>;
#[cfg(not(target_os = "linux"))]
type ListenerGuard = Option<()>;

async fn bind_listener(
    listener: &config::ListenerConfig,
) -> Result<(Socket, String, ListenerGuard), String> {
    match (listener.port, &listener.path) {
        (Some(port), None) => {
            let addr = address(&listener.host, port);
            let socket = bind_tcp(&addr, listener.bind_interface.as_deref()).await?;
            Ok((socket.into(), addr, None))
        }
        #[cfg(target_os = "linux")]
        (None, Some(path)) => {
            let (socket, guard) = admin_socket::bind_listener(
                std::path::Path::new(path),
                listener.socket_mode()?,
                listener.group.as_deref(),
            )?;
            Ok((socket.into(), path.clone(), Some(guard)))
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        (None, Some(path)) => {
            use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
            if listener.mode.is_some() || listener.group.is_some() {
                return Err(format!(
                    "{path}: [[listeners]] `mode` and `group` need Linux"
                ));
            }
            let p = std::path::Path::new(path);
            let parent = match p.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => std::path::Path::new("."),
            };
            let canonical = std::fs::canonicalize(parent)
                .map_err(|e| format!("Failed to listen on {path}: {}: {e}", parent.display()))?;
            // SAFETY: geteuid has no preconditions and cannot fail.
            let own_uid = unsafe { libc::geteuid() };
            for (depth, dir) in canonical.ancestors().enumerate() {
                let meta = std::fs::metadata(dir)
                    .map_err(|e| format!("Failed to listen on {path}: {}: {e}", dir.display()))?;
                let mode = meta.mode();
                if meta.uid() != 0 && meta.uid() != own_uid {
                    return Err(format!(
                        "Failed to listen on {path}: {} belongs to another user",
                        dir.display()
                    ));
                }
                if depth == 0 && (mode & 0o022 != 0) {
                    return Err(format!(
                        "Failed to listen on {path}: {} is writable by other users",
                        dir.display()
                    ));
                }
                if depth > 0 && (mode & 0o1000 == 0) && (mode & 0o022 != 0) {
                    return Err(format!(
                        "Failed to listen on {path}: {} is writable by other users without the sticky bit",
                        dir.display()
                    ));
                }
            }
            if std::os::unix::net::UnixStream::connect(p).is_ok() {
                return Err(format!(
                    "Failed to listen on {path}: another process serves this socket"
                ));
            }
            // Refuse to unlink symlinks; only remove stale socket files.
            if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_socket()) {
                std::fs::remove_file(p).map_err(|e| format!("Failed to listen on {path}: {e}"))?;
            }
            let socket = tokio::net::UnixListener::bind(p)
                .map_err(|e| format!("Failed to listen on {}: {}", path, e))?;
            if let Err(e) = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)) {
                let _ = std::fs::remove_file(p);
                return Err(format!("Failed to listen on {path}: {e}"));
            }
            Ok((socket.into(), path.clone(), None))
        }
        _ => Err("Each [[listeners]] entry needs either `port` or `path`".to_string()),
    }
}

/// Resolves on Ctrl+C or, on Unix, on `terminate`'s SIGTERM: what service
/// managers and container runtimes send to stop the daemon.
async fn shutdown_signal(#[cfg(unix)] mut terminate: signal::unix::Signal) {
    #[cfg(unix)]
    tokio::select! {
        _ = signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    #[cfg(not(unix))]
    let _ = signal::ctrl_c().await;
}

/// What `build_auth` sets up: the settings, the plugins that check
/// credentials, and dynamic security when it is one of them.
type Auth = (
    ServerAuthConfig,
    Vec<Arc<dyn Plugin>>,
    Option<Arc<DynamicSecurity>>,
);

/// SCRAM authentication over `store`, with the decoy secret of
/// `scram_secret_file` when `config` names one.
fn scram_auth<S: ScramCredentialStore + ?Sized>(
    store: Arc<S>,
    config: &config::AuthConfig,
    create_files: bool,
) -> Result<ScramAuth<S>, String> {
    let auth = ScramAuth::new(store).require_channel_binding(config.scram_require_channel_binding);
    Ok(match &config.scram_secret_file {
        Some(path) => match load_scram_secret(path, create_files)? {
            Some(secret) => auth.decoy_secret(secret),
            None => auth,
        },
        None => auth,
    })
}

/// The 32 bytes in the file at `path`. A missing file is created with
/// random bytes when `create` is set, and gives `None` otherwise.
fn load_scram_secret(path: &str, create: bool) -> Result<Option<[u8; 32]>, String> {
    use std::io::Write;

    let wrong_length =
        |len: usize| format!("{path}: the SCRAM secret must be 32 bytes, found {len}");
    match std::fs::read(path) {
        Ok(bytes) => {
            return <[u8; 32]>::try_from(bytes.as_slice())
                .map(Some)
                .map_err(|_| wrong_length(bytes.len()));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{path}: {e}")),
    }
    if !create {
        return Ok(None);
    }
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|e| format!("no random bytes for {path}: {e}"))?;
    let temp = format!("{path}.{}.tmp", std::process::id());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(&secret)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("{path}: {e}"));
    }
    Ok(Some(secret))
}

/// The authentication and access control of `config`, adding the files it
/// loads to `reloadable` and its JWT authentication to `jwt`.
fn build_auth(
    config: &config::AuthConfig,
    reloadable: &mut Vec<Arc<dyn Reload>>,
    jwt: &mut Vec<Arc<JwtAuth>>,
    main: bool,
    create_files: bool,
) -> Result<Auth, String> {
    let table = if main { "[auth]" } else { "[listeners.auth]" };
    // Without authentication these would be ignored, letting everyone in
    let authenticating = [
        ("password_file", config.password_file.is_some()),
        ("dynamic_security", config.dynamic_security.is_some()),
        ("jwt", config.jwt.is_some()),
        (
            "user_url",
            config.http.as_ref().is_some_and(|h| h.user_url.is_some()),
        ),
        (
            "superuser_url",
            config
                .http
                .as_ref()
                .is_some_and(|h| h.superuser_url.is_some()),
        ),
    ];
    if let Some((key, _)) = authenticating
        .iter()
        .find(|(_, set)| *set && !config.enabled)
    {
        return Err(format!(
            "`{key}` is set in {table} but `enabled` is false, so no client would be \
             authenticated; set `enabled = true` or remove `{key}`"
        ));
    }

    if let Some(path) = &config.dynamic_security {
        if config.jwt.is_some() {
            return Err(
                "dynamic_security cannot be combined with [auth.jwt]: dynamic security owns \
                 the users"
                    .to_string(),
            );
        }
        if config.password_file.is_some() || config.acl_file.is_some() {
            return Err("dynamic_security replaces password_file and acl_file".to_string());
        }
        if !main {
            return Err("dynamic_security is only supported in [auth]".to_string());
        }
        let security = Arc::new(DynamicSecurity::load(path)?);
        info!("Loaded dynamic security from {}", path);
        reloadable.push(security.clone());
        let mut value = ServerAuthConfig::default();
        value.require_auth = config.enabled;
        value.allow_anonymous = config.allow_anonymous;
        // SCRAM-SHA-256 for the clients whose password was set with keys
        let scram = Arc::new(scram_auth(security.clone(), config, create_files)?);
        return Ok((value, vec![security.clone(), scram], Some(security)));
    }

    let http = match &config.http {
        Some(http) => Some((
            Arc::new(HttpAuth::from_config(http)?),
            http.user_url.is_some(),
            http.acl_url.is_some(),
        )),
        None => None,
    };
    let (http_users, http_acl) = http
        .as_ref()
        .map_or((false, false), |(_, users, acl)| (*users, *acl));
    // Each URL replaces the file doing the same check
    if (http_users && config.password_file.is_some()) || (http_acl && config.acl_file.is_some()) {
        return Err("[auth.http] URLs replace password_file and acl_file".to_string());
    }

    let mut plugins: Vec<Arc<dyn Plugin>> = Vec::new();
    if let Some(settings) = &config.jwt {
        // `--check` sets `create_files = false`; avoid live network JWKS fetches during validation
        let auth = Arc::new(JwtAuth::from_config_with_fetch(settings, create_files)?);
        if auth.has_key_file() {
            reloadable.push(auth.clone());
        }
        jwt.push(auth.clone());
        plugins.push(auth);
    }
    if let Some(path) = &config.password_file {
        let validator = Arc::new(Reloadable::load(path, load_credentials)?);
        info!("Loaded credentials from {}", path);
        reloadable.push(validator.clone());
        plugins.push(validator.clone());
        plugins.push(Arc::new(scram_auth(validator, config, create_files)?));
    }
    // Without authentication, only its access control is used
    if let Some((auth, _, _)) = http.filter(|_| config.enabled || http_acl) {
        if auth.is_reloadable() {
            reloadable.push(auth.clone());
        }
        plugins.push(auth);
    }
    if let Some(path) = &config.acl_file {
        let acl = Arc::new(Reloadable::load(path, load_acl_file)?);
        info!("Loaded topic access control from {}", path);
        reloadable.push(acl.clone());
        plugins.push(acl);
    }

    let mut value = ServerAuthConfig::default();
    value.require_auth = config.enabled;
    value.allow_anonymous = config.allow_anonymous;
    Ok((value, plugins, None))
}

/// Loads the `[[plugins]]` in order, with their names, adding each to
/// `reloadable`.
#[cfg(feature = "wasm")]
async fn load_plugins(
    plugins: &[config::PluginConfig],
    plugin_timeout: Duration,
    broker: &LocalConnector,
    reloadable: &mut Vec<Arc<dyn Reload>>,
) -> Result<Vec<(String, Arc<dyn Plugin>)>, String> {
    if plugins.is_empty() {
        return Ok(Vec::new());
    }
    let runtime =
        wasm::Runtime::new().map_err(|e| format!("Failed to start WebAssembly: {e:#}"))?;
    let cpus = std::thread::available_parallelism().map_or(1, Into::into);
    let mut loaded = Vec::new();
    for plugin in plugins {
        let name = plugin.name().into_owned();
        let settings = wasm::PluginSettings {
            name: name.clone(),
            path: plugin.path.clone(),
            config: plugin.config.clone().into_iter().collect(),
            allow_http: plugin.allow_http.clone(),
            allow_sockets: plugin.allow_sockets.clone(),
            instances: plugin.instances.unwrap_or(cpus),
            timeout: plugin
                .timeout_ms
                .map_or(plugin_timeout, Duration::from_millis),
            memory: plugin
                .memory_mb
                .checked_shl(20)
                .ok_or_else(|| format!("Plugin `{name}`: `memory_mb` overflows"))?,
            broker: Some(broker.clone()),
        };
        let loaded_plugin = wasm::WasmPlugin::load(&runtime, settings)
            .await
            .map_err(|e| format!("Failed to load plugin `{name}`: {e:#}"))?;
        info!("Loaded plugin `{}` from {}", name, plugin.path.display());
        reloadable.push(Arc::new(wasm::Reloader::new(
            Arc::clone(&loaded_plugin),
            runtime.clone(),
        )));
        loaded.push((name, loaded_plugin as Arc<dyn Plugin>));
    }
    Ok(loaded)
}

#[cfg(not(feature = "wasm"))]
async fn load_plugins(
    plugins: &[config::PluginConfig],
    _plugin_timeout: Duration,
    _broker: &LocalConnector,
    _reloadable: &mut Vec<Arc<dyn Reload>>,
) -> Result<Vec<(String, Arc<dyn Plugin>)>, String> {
    if plugins.is_empty() {
        Ok(Vec::new())
    } else {
        Err(
            "[[plugins]] is configured, but this mercuriod was built without \
             WebAssembly plugin support"
                .to_string(),
        )
    }
}

/// Rereads the ACL, password, dynamic security and JWT key files, the TLS
/// certificates, keys and CRLs and the WebAssembly plugins on SIGHUP, as
/// the `reload` command does. ACL and plugin changes apply to every later
/// check or call; password and TLS changes apply to later connections.
#[cfg(unix)]
async fn reload_on_sighup(mut hangup: signal::unix::Signal, files: Arc<[Arc<dyn Reload>]>) {
    while hangup.recv().await.is_some() {
        info!("Received SIGHUP, reloading");
        let files = Arc::clone(&files);
        let _ = tokio::task::spawn_blocking(move || reload::reload_all(&files)).await;
    }
}

fn load_acl_file(path: &str) -> Result<AclFile, String> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read ACL file {}: {}", path, e))?;
    AclFile::parse(&contents).map_err(|e| format!("Invalid ACL file {}: {}", path, e))
}

fn load_credentials(path: &str) -> Result<HashedCredentialValidator, String> {
    let loaded = password_file::load(path)?;
    Ok(HashedCredentialValidator::new(loaded.hashes).with_scram(loaded.scram))
}

/// Add or update a user in the password file.
fn add_or_update_user(path: &str, username: &str) -> Result<(), Box<dyn std::error::Error>> {
    password_file::check_username(username)?;
    let Some(prepared) = mercurio_scram::prepare_username(username) else {
        return Err("The user name cannot be prepared with SASLprep, for SCRAM-SHA-256".into());
    };
    if prepared != username {
        return Err(format!(
            "user name \"{username}\" is not in SASLprep form; use \"{prepared}\""
        )
        .into());
    }
    let mut users = password_file::read_users(path)?;
    check_prepared_name_is_free(&users, username)?;
    let password = prompt_new_password(username)?;

    let (hash, scram) = credentials::hash_new_password(&password)?;

    users.insert(
        username.to_string(),
        password_file::User {
            hash,
            scram: Some(scram),
        },
    );
    password_file::write_users(path, &users)?;

    eprintln!("User `{}` added/updated in `{}`", username, path);
    Ok(())
}

/// Refuses a `username` that is the same user as another one of `users`
/// after SASLprep, since they would share one SCRAM login.
fn check_prepared_name_is_free(
    users: &std::collections::BTreeMap<String, password_file::User>,
    username: &str,
) -> Result<(), String> {
    let prepared = mercurio_scram::prepare_username(username);
    match users.keys().find(|other| {
        other.as_str() != username && mercurio_scram::prepare_username(other) == prepared
    }) {
        Some(other) => Err(format!(
            "User `{username}` is the same user as `{other}` after SASLprep"
        )),
        None => Ok(()),
    }
}

/// Asks for a new password twice.
fn prompt_new_password(username: &str) -> Result<String, Box<dyn std::error::Error>> {
    let password = rpassword::prompt_password(format!("Password for `{}`: ", username))?;
    if password.is_empty() {
        return Err("Password cannot be empty".into());
    }
    let confirm = rpassword::prompt_password("Confirm password: ")?;
    if password != confirm {
        return Err("Passwords do not match".into());
    }
    Ok(password)
}

/// Delete a user from the password file.
fn delete_user(path: &str, username: &str) -> Result<(), Box<dyn std::error::Error>> {
    let mut users = password_file::read_users(path)?;
    if users.remove(username).is_none() {
        return Err(format!("User `{}` not found in `{}`", username, path).into());
    }
    password_file::write_users(path, &users)?;
    eprintln!("User `{}` deleted from `{}`", username, path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        add_or_update_user, address, build_auth, check_prepared_name_is_free, config,
        load_scram_secret,
    };

    fn auth(toml: &str) -> config::AuthConfig {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn test_authentication_settings_need_authentication_enabled() {
        for (toml, key) in [
            ("password_file = \"/nonexistent/passwd\"\n", "password_file"),
            (
                "dynamic_security = \"/nonexistent/dynsec.json\"\n",
                "dynamic_security",
            ),
            ("[http]\nuser_url = \"http://h/user\"\n", "user_url"),
            // A user name nobody checked would make anyone a superuser
            (
                "[http]\nacl_url = \"http://h/acl\"\nsuperuser_url = \"http://h/su\"\n",
                "superuser_url",
            ),
        ] {
            for main in [true, false] {
                let Err(error) =
                    build_auth(&auth(toml), &mut Vec::new(), &mut Vec::new(), main, true)
                else {
                    panic!("{toml}: accepted");
                };
                assert!(
                    error.contains(&format!("`{key}`")) && error.contains("`enabled`"),
                    "{toml}: {error}"
                );
            }
        }
    }

    #[test]
    fn test_scram_secret_file_is_created_once_and_read_back() {
        let dir = std::env::temp_dir().join(format!("mercuriod-scram-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret");
        let name = path.to_str().unwrap();

        // Checking a configuration leaves the file alone
        assert_eq!(load_scram_secret(name, false).unwrap(), None);
        assert!(!path.exists());

        let first = load_scram_secret(name, true).unwrap().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), first);
        assert_eq!(load_scram_secret(name, true).unwrap(), Some(first));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        std::fs::write(&path, b"short").unwrap();
        for create in [false, true] {
            let error = load_scram_secret(name, create).unwrap_err();
            assert!(
                error.contains(name) && error.contains("32 bytes"),
                "{error}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_access_control_works_without_authentication() {
        let (value, plugins, _) = build_auth(
            &auth("[http]\nacl_url = \"http://h/acl\"\n"),
            &mut Vec::new(),
            &mut Vec::new(),
            true,
            true,
        )
        .map_err(|e| panic!("{e}"))
        .unwrap();
        assert!(!value.require_auth);
        assert_eq!(plugins.len(), 1);

        let acl = std::env::temp_dir().join(format!("mercuriod-acl-{}", std::process::id()));
        std::fs::write(&acl, "topic read public/#\n").unwrap();
        let result = build_auth(
            &auth(&format!("acl_file = \"{}\"\n", acl.display())),
            &mut Vec::new(),
            &mut Vec::new(),
            true,
            true,
        );
        std::fs::remove_file(&acl).unwrap();
        let (value, plugins, _) = result.map_err(|e| panic!("{e}")).unwrap();
        assert!(!value.require_auth);
        assert_eq!(plugins.len(), 1);
    }

    #[test]
    fn test_a_superuser_endpoint_alone_is_used() {
        let (_, plugins, _) = build_auth(
            &auth("enabled = true\n[http]\nsuperuser_url = \"http://h/su\"\n"),
            &mut Vec::new(),
            &mut Vec::new(),
            true,
            true,
        )
        .map_err(|e| panic!("{e}"))
        .unwrap();
        assert_eq!(plugins.len(), 1);
    }

    #[test]
    fn test_http_auth_tls_files_are_reloadable() {
        let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/http-auth");
        for (tls, reloaded) in [
            (String::new(), false),
            (format!("ca_path = \"{fixtures}/ca.pem\"\n"), true),
        ] {
            let mut reloadable = Vec::new();
            build_auth(
                &auth(&format!(
                    "enabled = true\n[http]\nuser_url = \"https://h/u\"\n{tls}"
                )),
                &mut reloadable,
                &mut Vec::new(),
                true,
                true,
            )
            .map_err(|e| panic!("{e}"))
            .unwrap();
            let items: Vec<_> = reloadable.iter().map(|file| file.item()).collect();
            assert_eq!(items.contains(&"http-auth"), reloaded, "{tls}: {items:?}");
        }
    }

    /// A broker with the authentication `toml` sets up; its port.
    async fn broker_with(toml: &str) -> u16 {
        use mercurio_server::server::{ListenerConfig, Server, ServerConfig, Transport};

        let (value, plugins, _) =
            build_auth(&auth(toml), &mut Vec::new(), &mut Vec::new(), true, true)
                .map_err(|e| panic!("{e}"))
                .unwrap();
        let mut config = ServerConfig::default();
        config.auth = value;
        config.plugins = plugins;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(
            Server::builder()
                .config(config)
                .listener(ListenerConfig::new(listener, Transport::Mqtt))
                .run(std::future::pending::<()>()),
        );
        port
    }

    /// Logs `username` in with `password`, by SCRAM-SHA-256 or as a plain
    /// user name and password.
    async fn login(port: u16, username: &str, password: &str, scram: bool) -> bool {
        use mercurio_client::{ConnectOptions, MqttClient, ScramSha256};

        let options = ConnectOptions::new("127.0.0.1", port).client_id(username);
        let options = if scram {
            options.authenticator(ScramSha256::new(username, password))
        } else {
            options.username(username).password(password.to_string())
        };
        match MqttClient::connect(options).await {
            Ok(client) => {
                if scram {
                    client.reauthenticate().await.unwrap();
                }
                let _ = client.disconnect().await;
                true
            }
            Err(_) => false,
        }
    }

    /// Both logins of `alice`, whose password is `secret`, and of `legacy`,
    /// whose password `old` was set without SCRAM keys.
    async fn check_logins(port: u16) {
        assert!(login(port, "alice", "secret", true).await);
        assert!(login(port, "alice", "secret", false).await);
        assert!(!login(port, "alice", "wrong", true).await);
        assert!(!login(port, "nobody", "secret", true).await);
        assert!(login(port, "legacy", "old", false).await);
        assert!(!login(port, "legacy", "old", true).await);
    }

    #[test]
    fn test_passwd_refuses_names_scram_cannot_hold_apart() {
        use crate::password_file::User;
        let users = [("user".to_string(), User::new("$6$c2FsdA==$aGFzaA=="))]
            .into_iter()
            .collect();
        assert!(check_prepared_name_is_free(&users, "us\u{00AD}er").is_err());
        assert!(check_prepared_name_is_free(&users, "user").is_ok());
        assert!(check_prepared_name_is_free(&users, "other").is_ok());
        let path = std::env::temp_dir().join(format!("mercuriod-passwd-{}", std::process::id()));
        let error = add_or_update_user(path.to_str().unwrap(), "\u{00AD}").unwrap_err();
        assert!(error.to_string().contains("SASLprep"), "{error}");
        let error = add_or_update_user(path.to_str().unwrap(), "us\u{00AD}er").unwrap_err();
        assert!(error.to_string().contains("use \"user\""), "{error}");
    }

    fn argon2_hash(password: &str) -> String {
        use argon2::{Argon2, PasswordHasher};

        Argon2::default()
            .hash_password(password.as_bytes())
            .unwrap()
            .to_string()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_scram_logs_in_against_the_password_file() {
        use crate::password_file::{write_users, User};

        let path = std::env::temp_dir().join(format!("mercuriod-scram-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let (hash, scram) = crate::credentials::hash_new_password("secret").unwrap();
        let users = [
            (
                "alice".to_string(),
                User {
                    hash,
                    scram: Some(scram),
                },
            ),
            ("legacy".to_string(), User::new(argon2_hash("old"))),
        ];
        write_users(path, &users.into_iter().collect()).unwrap();
        let port = broker_with(&format!("enabled = true\npassword_file = \"{path}\"\n")).await;
        std::fs::remove_file(path).unwrap();
        check_logins(port).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_scram_logs_in_against_dynamic_security() {
        use crate::dynsec::DynamicSecurity;

        let path =
            std::env::temp_dir().join(format!("mercuriod-scram-dynsec-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let _ = std::fs::remove_file(path);
        DynamicSecurity::init(path, "alice", "secret").unwrap();
        // A client of an older release, without SCRAM keys
        let mut file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        file["clients"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({ "username": "legacy", "password": argon2_hash("old") }));
        std::fs::write(path, file.to_string()).unwrap();

        let port = broker_with(&format!("enabled = true\ndynamic_security = \"{path}\"\n")).await;
        std::fs::remove_file(path).unwrap();
        check_logins(port).await;
    }

    #[test]
    fn test_ipv6_hosts_are_bracketed() {
        assert_eq!(address("::", 1883), "[::]:1883");
        assert_eq!(address("[::1]", 1883), "[::1]:1883");
        assert_eq!(address("0.0.0.0", 1883), "0.0.0.0:1883");
        assert_eq!(address("localhost", 1883), "localhost:1883");
    }
}
