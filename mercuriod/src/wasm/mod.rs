//! WebAssembly plugins: components implementing `wit/plugin.wit`, run in a
//! sandbox and adapted to the server's plugin chain.

mod convert;
mod guest;
mod pool;
mod publish;
mod runtime;
mod sandbox;
#[cfg(test)]
mod tests;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::Context;
use bytes::Bytes;
use mercurio_core::reason::ReasonCode;
use mercurio_server::plugin::{
    ready, Access, AuthExchange, AuthResult, BoxFuture, ClientInfo, Credentials, Decision, Event,
    MessageAction, Plugin, PluginKind, PluginMessage, PluginStatus,
};
use wasmtime::component::Component;

use crate::reload::Reload;
use guest::Pre;
use mercurio_server::server::LocalConnector;
use pool::{Health, Pool};
use publish::Publisher;
pub use runtime::Runtime;
use runtime::{
    bindings::{
        self,
        mercurio::plugin::types::{self as wit, Hooks},
    },
    bindings_0_1,
};
use sandbox::{Allowed, Kv, State};

/// The export a plugin implements, before its version.
const INTERFACE: &str = "mercurio:plugin/guest@";

/// The interface versions a plugin may be built for, oldest first:
/// wasmtime matches any patch release of a 0.x minor to the version the
/// bindings name.
const VERSIONS: [&str; 2] = ["0.1", "0.2"];

/// Maximum payload size accepted when a plugin replaces a message or replies
/// to a `$CONTROL` command.
const MAX_RETURN_BYTES: usize = 1024 * 1024;

/// Maximum per-client enhanced authentication state or challenge data a plugin
/// may ask the host to hold or send.
const MAX_AUTH_BYTES: usize = 64 * 1024;

/// How to load and confine one plugin.
pub struct PluginSettings {
    pub name: String,
    /// The component, a `.wasm` file
    pub path: PathBuf,
    /// Passed to the plugin's `init`
    pub config: Vec<(String, String)>,
    /// Hosts it may send HTTP requests to, `host` (HTTPS) or `host:port`
    pub allow_http: Vec<String>,
    /// Addresses it may open sockets to, `address:port`
    pub allow_sockets: Vec<String>,
    /// How many copies may run at once
    pub instances: usize,
    /// How long one call may run
    pub timeout: Duration,
    /// Bytes of memory each copy may use
    pub memory: usize,
    /// Where the plugin's messages go; without it, publishing fails
    pub broker: Option<LocalConnector>,
}

/// A WebAssembly plugin in the server's plugin chain.
pub struct WasmPlugin {
    settings: PluginSettings,
    loaded: RwLock<Arc<Loaded>>,
    /// Kept across reloads, so the new code sees what the old stored
    kv: Arc<Kv>,
    /// Kept across reloads, so failures count since the broker started
    health: Arc<Health>,
    /// Kept across reloads, with its rate limit
    publisher: Arc<Publisher>,
}

struct Loaded {
    pool: Pool,
    /// The interface version the plugin was built for, such as `0.2.0`
    interface: String,
    hooks: Hooks,
    auth_methods: Vec<String>,
}

impl WasmPlugin {
    /// Compiles the plugin, makes its first copy and runs its `init`.
    pub async fn load(runtime: &Runtime, settings: PluginSettings) -> anyhow::Result<Arc<Self>> {
        let kv = Arc::new(Kv::default());
        let health = Arc::new(Health::default());
        let publisher = Arc::new(Publisher::new(&settings.name, settings.broker.clone()));
        let loaded = Loaded::new(
            runtime,
            &settings,
            Arc::clone(&kv),
            Arc::clone(&health),
            Arc::clone(&publisher),
        )
        .await?;
        Ok(Arc::new(WasmPlugin {
            settings,
            loaded: RwLock::new(Arc::new(loaded)),
            kv,
            health,
            publisher,
        }))
    }

    /// Rereads the plugin's file and, once its first copy has run `init`,
    /// replaces the running code with it. Calls already running finish on
    /// the old code; on error the old code stays. The settings stay too.
    pub async fn reload(&self, runtime: &Runtime) -> anyhow::Result<()> {
        let loaded = Loaded::new(
            runtime,
            &self.settings,
            Arc::clone(&self.kv),
            Arc::clone(&self.health),
            Arc::clone(&self.publisher),
        )
        .await?;
        *self.loaded.write().unwrap() = Arc::new(loaded);
        Ok(())
    }

    /// The current code, which a reload may replace while a call runs.
    fn loaded(&self) -> Arc<Loaded> {
        Arc::clone(&self.loaded.read().unwrap())
    }

    /// The code, if it implements `hook`.
    fn with(&self, hook: Hooks) -> Option<Arc<Loaded>> {
        let loaded = self.loaded();
        loaded.hooks.contains(hook).then_some(loaded)
    }
}

/// Reloads a plugin on SIGHUP, next to the daemon's files.
pub struct Reloader {
    plugin: Arc<WasmPlugin>,
    runtime: Runtime,
    path: String,
}

impl Reloader {
    pub fn new(plugin: Arc<WasmPlugin>, runtime: Runtime) -> Reloader {
        let path = plugin.settings.path.display().to_string();
        Reloader {
            plugin,
            runtime,
            path,
        }
    }
}

impl Reload for Reloader {
    fn reload(&self) -> Result<(), String> {
        // Called from a thread of the multi-threaded runtime
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(self.plugin.reload(&self.runtime))
        })
        .map_err(|e| format!("{e:#}"))
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn item(&self) -> &str {
        self.plugin.name()
    }
}

impl Loaded {
    async fn new(
        runtime: &Runtime,
        settings: &PluginSettings,
        kv: Arc<Kv>,
        health: Arc<Health>,
        publisher: Arc<Publisher>,
    ) -> anyhow::Result<Self> {
        let path = settings.path.clone();
        let engine = runtime.engine.clone();
        // Compiling takes tens of milliseconds, too long for a runtime
        // thread of a running broker
        let component = tokio::task::spawn_blocking(move || {
            let bytes =
                std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            Component::from_binary(&engine, &bytes)
                .map_err(anyhow::Error::from)
                .with_context(|| format!("compiling {}", path.display()))
        })
        .await??;
        let path = &settings.path;
        let (interface, minor) = check_version(runtime, &component, path)?;
        let pre = runtime
            .linker
            .instantiate_pre(&component)
            .and_then(|pre| match minor {
                "0.1" => bindings_0_1::PluginPre::new(pre).map(Pre::V0_1),
                _ => bindings::PluginPre::new(pre).map(Pre::V0_2),
            })
            .map_err(anyhow::Error::from)
            .with_context(|| format!("linking {}", path.display()))?;
        let allowed = Allowed::parse(&settings.allow_http, &settings.allow_sockets)?;
        let name: Arc<str> = settings.name.as_str().into();
        let memory = settings.memory;
        let make = {
            let name = Arc::clone(&name);
            Box::new(move || {
                State::new(
                    Arc::clone(&name),
                    &allowed,
                    memory,
                    Arc::clone(&kv),
                    Arc::clone(&publisher),
                )
            })
        };
        let pool = Pool::new(
            name,
            pre,
            make,
            settings.config.clone(),
            settings.timeout,
            settings.instances,
            health,
        );
        let (instance, registration) = pool.create().await?;
        pool.put(instance);
        Ok(Loaded {
            pool,
            interface,
            hooks: registration.hooks,
            auth_methods: registration.auth_methods,
        })
    }
}

/// Refuses a component that doesn't export the plugin interface, or
/// exports a version of it this broker can't call. Returns the version it
/// exports and the one of [`VERSIONS`] that matches it.
fn check_version(
    runtime: &Runtime,
    component: &Component,
    path: &Path,
) -> anyhow::Result<(String, &'static str)> {
    let names: Vec<String> = component
        .component_type()
        .exports(&runtime.engine)
        .map(|(name, _)| name.to_string())
        .collect();
    let path = path.display();
    let Some(version) = names.iter().find_map(|name| name.strip_prefix(INTERFACE)) else {
        anyhow::bail!(
            "{path}: not a mercurio plugin, it exports {}",
            if names.is_empty() {
                "nothing".to_string()
            } else {
                names.join(", ")
            }
        );
    };
    let Some(minor) = compatible(version) else {
        anyhow::bail!(
            "{path}: built for {INTERFACE}{version}, this broker supports {}",
            VERSIONS.join(" and ")
        );
    };
    Ok((version.to_string(), minor))
}

/// The interface of [`VERSIONS`] wasmtime's export lookup matches
/// `version` to: any patch release of the same 0.x minor, with no
/// pre-release or build suffix.
fn compatible(version: &str) -> Option<&'static str> {
    VERSIONS.into_iter().find(|minor| {
        version
            .strip_prefix(minor)
            .and_then(|patch| patch.strip_prefix('.'))
            .is_some_and(|patch| !patch.is_empty() && patch.bytes().all(|b| b.is_ascii_digit()))
    })
}

impl Plugin for WasmPlugin {
    fn name(&self) -> &str {
        &self.settings.name
    }

    fn status(&self) -> PluginStatus {
        let loaded = self.loaded();
        let has = |hook| loaded.hooks.contains(hook);
        let hooks: Vec<&str> = [
            (has(Hooks::AUTHENTICATE), "authenticate"),
            (!loaded.auth_methods.is_empty(), "begin_auth"),
            (has(Hooks::AUTHORIZE), "authorize"),
            (has(Hooks::AUTHORIZE_CONTROL), "authorize_control"),
            (has(Hooks::ON_MESSAGE), "on_message"),
            (has(Hooks::ON_EVENT), "on_event"),
            (has(Hooks::ON_TICK), "on_tick"),
            (has(Hooks::ON_CONTROL), "on_control"),
        ]
        .into_iter()
        .filter_map(|(registered, hook)| registered.then_some(hook))
        .collect();
        let mut status = PluginStatus::new(self.name(), PluginKind::Wasm).with_hooks(&hooks);
        status.instances = Some(loaded.pool.live());
        status.failures = Some(self.health.failures());
        status.last_error = self.health.last_error();
        status.interface = Some(loaded.interface.clone());
        status
    }

    fn authenticate<'a>(
        &'a self,
        client: &'a ClientInfo,
        credentials: &'a Credentials<'a>,
    ) -> BoxFuture<'a, Decision> {
        let Some(loaded) = self.with(Hooks::AUTHENTICATE) else {
            return ready(Decision::Defer);
        };
        let client = convert::client(client);
        let (username, password) = (
            credentials.username.to_string(),
            credentials.password.to_vec(),
        );
        Box::pin(async move {
            loaded
                .pool
                .call("authenticate", move |i| {
                    Box::pin(async move {
                        i.guest
                            .authenticate(&mut i.store, &client, &username, &password)
                            .await
                    })
                })
                .await
                .map_or(Decision::Deny, convert::decision)
        })
    }

    fn begin_auth(&self, client: &ClientInfo, method: &str) -> Option<Box<dyn AuthExchange>> {
        let loaded = self.loaded();
        if !loaded.auth_methods.iter().any(|m| m == method) {
            return None;
        }
        Some(Box::new(WasmAuth {
            loaded,
            client: convert::client(client),
            method: method.to_string(),
            state: None,
        }))
    }

    fn authorize<'a>(
        &'a self,
        client: &'a ClientInfo,
        topic: &'a str,
        access: Access,
    ) -> BoxFuture<'a, Decision> {
        let Some(loaded) = self.with(Hooks::AUTHORIZE) else {
            return ready(Decision::Defer);
        };
        // An access the plugin interface doesn't know yet
        let Some(access) = convert::access(access) else {
            return ready(Decision::Deny);
        };
        let client = convert::client(client);
        let topic = topic.to_string();
        Box::pin(async move {
            loaded
                .pool
                .call("authorize", move |i| {
                    Box::pin(async move {
                        i.guest
                            .authorize(&mut i.store, &client, &topic, access)
                            .await
                    })
                })
                .await
                .map_or(Decision::Deny, convert::decision)
        })
    }

    fn authorize_control<'a>(
        &'a self,
        client: &'a ClientInfo,
        topic: &'a str,
    ) -> BoxFuture<'a, Decision> {
        let Some(loaded) = self.with(Hooks::AUTHORIZE_CONTROL) else {
            return ready(Decision::Defer);
        };
        let client = convert::client(client);
        let topic = topic.to_string();
        Box::pin(async move {
            loaded
                .pool
                .call("authorize_control", move |i| {
                    Box::pin(async move {
                        i.guest
                            .authorize_control(&mut i.store, &client, &topic)
                            .await
                    })
                })
                .await
                .map_or(Decision::Deny, convert::decision)
        })
    }

    fn on_message<'a>(
        &'a self,
        client: &'a ClientInfo,
        message: &'a mut PluginMessage,
    ) -> BoxFuture<'a, MessageAction> {
        let Some(loaded) = self.with(Hooks::ON_MESSAGE) else {
            return ready(MessageAction::Continue);
        };
        if self.publisher.is_own(client) {
            return ready(MessageAction::Continue);
        }
        let client = convert::client(client);
        let converted = convert::message(message);
        Box::pin(async move {
            let action = loaded
                .pool
                .call("on_message", move |i| {
                    Box::pin(
                        async move { i.guest.on_message(&mut i.store, &client, &converted).await },
                    )
                })
                .await;
            match action {
                Some(wit::MessageAction::Keep) => MessageAction::Continue,
                Some(wit::MessageAction::Replace(changed)) => {
                    if changed.payload.len() > MAX_RETURN_BYTES {
                        tracing::warn!(
                            plugin = %self.settings.name,
                            "Dropped replaced message of {} bytes (limit {})",
                            changed.payload.len(),
                            MAX_RETURN_BYTES
                        );
                        return MessageAction::Drop;
                    }
                    *message = convert::plugin_message(changed);
                    MessageAction::Continue
                }
                Some(wit::MessageAction::Drop) | None => MessageAction::Drop,
            }
        })
    }

    fn on_event<'a>(&'a self, event: &'a Event) -> BoxFuture<'a, ()> {
        let Some(loaded) = self.with(Hooks::ON_EVENT) else {
            return ready(());
        };
        let Some(event) = convert::event(event) else {
            return ready(());
        };
        Box::pin(async move {
            loaded
                .pool
                .call("on_event", move |i| {
                    Box::pin(async move { i.guest.on_event(&mut i.store, &event).await })
                })
                .await;
        })
    }

    fn on_tick(&self) -> BoxFuture<'_, ()> {
        let Some(loaded) = self.with(Hooks::ON_TICK) else {
            return ready(());
        };
        Box::pin(async move {
            loaded
                .pool
                .call("on_tick", |i| {
                    Box::pin(async move { i.guest.on_tick(&mut i.store).await })
                })
                .await;
        })
    }

    fn on_control<'a>(
        &'a self,
        client: &'a ClientInfo,
        path: &'a str,
        payload: Bytes,
    ) -> BoxFuture<'a, Option<Bytes>> {
        let Some(loaded) = self.with(Hooks::ON_CONTROL) else {
            return ready(None);
        };
        let client = convert::client(client);
        let path = path.to_string();
        Box::pin(async move {
            loaded
                .pool
                .call("on_control", move |i| {
                    Box::pin(async move {
                        i.guest
                            .on_control(&mut i.store, &client, &path, &payload)
                            .await
                    })
                })
                .await
                .flatten()
                .and_then(|reply| {
                    if reply.len() > MAX_RETURN_BYTES {
                        tracing::warn!(
                            plugin = %self.settings.name,
                            "Dropped control reply of {} bytes (limit {})",
                            reply.len(),
                            MAX_RETURN_BYTES
                        );
                        None
                    } else {
                        Some(Bytes::from(reply))
                    }
                })
        })
    }
}

/// One client's enhanced authentication with a plugin.
struct WasmAuth {
    loaded: Arc<Loaded>,
    client: wit::ClientInfo,
    method: String,
    /// What the plugin asked to keep after the last step
    state: Option<Vec<u8>>,
}

impl AuthExchange for WasmAuth {
    fn step<'a>(&'a mut self, data: Option<&'a Bytes>) -> BoxFuture<'a, AuthResult> {
        let client = self.client.clone();
        let state = self.state.take();
        let data = data.map(|data| data.to_vec());
        let method = self.method.clone();
        Box::pin(async move {
            let result = self
                .loaded
                .pool
                .call("enhanced authentication", move |i| {
                    Box::pin(async move {
                        i.guest
                            .auth_step(
                                &mut i.store,
                                &client,
                                &method,
                                state.as_deref(),
                                data.as_deref(),
                            )
                            .await
                    })
                })
                .await;
            let Some(result) = result else {
                return AuthResult::failed(ReasonCode::NotAuthorized);
            };
            let (result, state) = convert::auth_result(result);
            let oversized_state = state.as_ref().is_some_and(|s| s.len() > MAX_AUTH_BYTES);
            let oversized_data = match &result {
                AuthResult::Continue(data) => data.len() > MAX_AUTH_BYTES,
                AuthResult::Success {
                    data: Some(data), ..
                } => data.len() > MAX_AUTH_BYTES,
                _ => false,
            };
            if oversized_state || oversized_data {
                tracing::warn!(
                    "Enhanced authentication plugin exceeded {MAX_AUTH_BYTES}-byte limit"
                );
                return AuthResult::failed(ReasonCode::NotAuthorized);
            }
            self.state = state;
            result
        })
    }
}

#[cfg(test)]
mod version_tests {
    use super::compatible;

    #[test]
    fn test_patch_releases_of_a_known_minor_are_compatible() {
        assert_eq!(compatible("0.1.0"), Some("0.1"));
        assert_eq!(compatible("0.1.7"), Some("0.1"));
        assert_eq!(compatible("0.2.0"), Some("0.2"));
        assert_eq!(compatible("0.2.3"), Some("0.2"));
        assert_eq!(compatible("0.3.0"), None);
        assert_eq!(compatible("0.10.0"), None);
        assert_eq!(compatible("0.1.0-rc1"), None);
        assert_eq!(compatible("0.1"), None);
        assert_eq!(compatible("0.20.0"), None);
    }
}
