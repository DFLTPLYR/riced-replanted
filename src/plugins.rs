use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use mlua::{Function, Lua, LuaSerdeExt, RegistryKey, Table, Value, Variadic};
use riced_extension_sdk::log;
use riced_extension_sdk::protocol::{MAX_LINE, MethodSpec, ToHost, ToPlugin, VERSION};
use serde_json::Value as Json;

const PENDING_MAX: usize = 64;
/// Store field names come from extensions and are short; a longer one cannot be
/// subscribed to without risking an oversized wire line.
const MAX_FIELD: usize = 256;
/// Messages waiting for the shell. Store snapshots do not use this queue, so
/// it only holds registrations and method replies; it is sized to hold every
/// reply the shell can have outstanding.
const QUEUE: usize = PENDING_MAX + 16;
/// Messages waiting to be written to one extension. A full queue means the
/// extension is not reading its socket; the shell retries the subscription.
const OUT_QUEUE: usize = 16;
/// Bound one poll's work so an event flood cannot stall a frame; the queue
/// holds registrations and results, which are never dropped.
const POLL_MAX: usize = 64;
/// Extensions are a handful of processes; this only stops a runaway client
/// from spawning reader threads without bound.
const MAX_CONNECTIONS: usize = 64;
const SCAN_EVERY: Duration = Duration::from_secs(1);
const FINGERPRINT_EVERY: Duration = Duration::from_secs(1);
/// The status file carries uptime, so it must be refreshed while idle.
const STATUS_EVERY: Duration = Duration::from_secs(1);
const RESTART_DELAY: Duration = Duration::from_secs(1);
const MAX_RESTART_DELAY: Duration = Duration::from_secs(32);

type Pending = Arc<Mutex<HashMap<u64, RegistryKey>>>;

/// Latest store snapshot per connection. A snapshot replaces the previous one
/// entirely, so a busy extension can publish faster than the shell reads
/// without losing data or filling the message queue.
type Latest = Arc<Mutex<HashMap<u64, Json>>>;

pub enum Update {
    Event(String, Json),
}

struct Handle {
    conn: u64,
    store: Json,
    alive: bool,
    state: Vec<String>,
    methods: HashMap<String, MethodSpec>,
    writer: SyncSender<Vec<u8>>,
    pending: Pending,
    next: Arc<AtomicU64>,
    requested: Arc<Mutex<HashSet<String>>>,
    pending_subscriptions: Arc<Mutex<HashSet<String>>>,
}

enum Incoming {
    Register {
        conn: u64,
        v: u32,
        name: String,
        state: Vec<String>,
        methods: HashMap<String, MethodSpec>,
        writer: SyncSender<Vec<u8>>,
    },
    Event {
        conn: u64,
        event: Json,
    },
    Result {
        conn: u64,
        id: u64,
        ok: bool,
        result: Json,
        error: Option<String>,
    },
    Closed {
        conn: u64,
    },
}

pub struct Plugins {
    socket: Option<PathBuf>,
    socket_id: Option<(u64, u64)>,
    started: Instant,
    last_status: Instant,
    _lock: Option<fs::File>,
    incoming: Receiver<Incoming>,
    latest: Latest,
    conns: HashMap<u64, String>,
    handles: HashMap<String, Handle>,
    supervisor: Option<Supervisor>,
    stop: Arc<AtomicBool>,
}

impl Plugins {
    /// Opens the extension socket and supervises executable entries in the profile's
    /// `extensions/` directory. `shell` is the profile's `shell.lua` path.
    pub fn start(shell: &Path) -> io::Result<Self> {
        Self::start_at(shell, crate::ipc::runtime_dir()?)
    }

    fn start_at(shell: &Path, runtime: PathBuf) -> io::Result<Self> {
        let profile_dir = shell.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "shell path has no parent")
        })?;
        let profile = profile_dir
            .file_name()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid profile name"))?
            .to_os_string();
        let socket = runtime.join(format!("{}.sock", crate::ipc::profile_id(profile_dir)?));
        let (incoming, stop, lock, latest) = listen(&socket)?;
        let socket_id = fs::metadata(&socket)
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()));
        let supervisor = Some(Supervisor::new(
            profile_dir.join("extensions"),
            socket.clone(),
            profile,
            profile_dir.to_path_buf(),
        ));
        let plugins = Self {
            socket: Some(socket),
            socket_id,
            started: Instant::now(),
            last_status: Instant::now(),
            _lock: Some(lock),
            incoming,
            latest,
            conns: HashMap::new(),
            handles: HashMap::new(),
            supervisor,
            stop,
        };
        // A profile with no extensions still needs a status record.
        plugins.write_status();
        Ok(plugins)
    }

    pub fn take_command(&self) -> Option<crate::ipc::Command> {
        crate::ipc::take(self.socket.as_ref()?.file_stem()?.to_str()?)
    }

    /// Mirrors registry liveness into `$XDG_RUNTIME_DIR/riced/<profile>.status`
    /// so `riced ipc status` reports without a daemon round-trip.
    fn write_status(&self) {
        let Some(path) = self.status_path() else {
            return;
        };
        let extensions = self
            .handles
            .iter()
            .map(|(name, handle)| {
                let mut methods: Vec<String> = handle.methods.keys().cloned().collect();
                methods.sort();
                (
                    name.clone(),
                    Json::Object(serde_json::Map::from_iter([
                        ("alive".to_owned(), Json::from(handle.alive)),
                        ("methods".to_owned(), Json::from(methods)),
                    ])),
                )
            })
            .collect();
        let document = Json::Object(serde_json::Map::from_iter([
            ("pid".to_owned(), Json::from(std::process::id())),
            (
                "uptime_s".to_owned(),
                Json::from(self.started.elapsed().as_secs()),
            ),
            ("extensions".to_owned(), extensions),
        ]));
        let temporary = path.with_extension(format!("status.tmp-{}", std::process::id()));
        let result = fs::write(
            &temporary,
            serde_json::to_vec(&document).unwrap_or_default(),
        )
        .and_then(|()| fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)))
        .and_then(|()| fs::rename(&temporary, &path));
        if let Err(error) = result {
            let _ = fs::remove_file(&temporary);
            log::warn!(target: "plugin.status", "cannot write status: {error}");
        }
    }

    fn status_path(&self) -> Option<PathBuf> {
        Some(self.socket.as_ref()?.with_extension("status"))
    }

    /// A registry with no socket or supervisor, used when plugins are not enabled (tests).
    #[cfg(test)]
    pub fn detached() -> Self {
        let (_tx, rx) = mpsc::channel();
        Self {
            socket: None,
            socket_id: None,
            started: Instant::now(),
            last_status: Instant::now(),
            _lock: None,
            incoming: rx,
            latest: Arc::new(Mutex::new(HashMap::new())),
            conns: HashMap::new(),
            handles: HashMap::new(),
            supervisor: None,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_event(event: Json) -> Self {
        Self::with_events([event])
    }

    #[cfg(test)]
    pub(crate) fn with_events(events: impl IntoIterator<Item = Json>) -> Self {
        let (tx, rx) = mpsc::channel();
        for event in events {
            tx.send(Incoming::Event { conn: 1, event }).unwrap();
        }
        let mut plugins = Self::test(rx);
        plugins.conns.insert(1, "demo".into());
        plugins
    }

    #[cfg(test)]
    fn test(incoming: Receiver<Incoming>) -> Self {
        Self {
            socket: None,
            socket_id: None,
            started: Instant::now(),
            last_status: Instant::now(),
            _lock: None,
            incoming,
            latest: Arc::new(Mutex::new(HashMap::new())),
            conns: HashMap::new(),
            handles: HashMap::new(),
            supervisor: None,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Builds `__riced_plugins` proxies for every known extension in this Lua state.
    pub fn install(&mut self, lua: &Lua) -> mlua::Result<()> {
        let globals = lua.globals();
        if globals.get::<Option<Table>>("__riced_plugins")?.is_none() {
            globals.set("__riced_plugins", lua.create_table()?)?;
        }
        let names = self.handles.keys().cloned().collect::<Vec<_>>();
        for name in names {
            self.install_one(lua, &name)?;
        }
        Ok(())
    }

    /// Discards callbacks from rejected or replaced Lua states.
    pub fn retain_pending(&mut self, lua: &Lua) {
        for handle in self.handles.values_mut() {
            handle
                .pending
                .lock()
                .unwrap()
                .retain(|_, key| lua.owns_registry_value(key));
        }
    }

    /// Applies extension messages. Returns whether anything should be redrawn, plus events
    /// that the caller must feed into `app:update`.
    pub fn poll(&mut self, lua: &Lua) -> mlua::Result<(bool, Vec<Update>)> {
        if let Some(supervisor) = &mut self.supervisor {
            supervisor.poll();
        }
        if self.last_status.elapsed() >= STATUS_EVERY {
            self.last_status = Instant::now();
            self.write_status();
        }
        let mut changed = false;
        let mut events = Vec::new();
        for _ in 0..POLL_MAX {
            let message = match self.incoming.try_recv() {
                Ok(message) => message,
                Err(_) => break,
            };
            match message {
                Incoming::Register {
                    conn,
                    v,
                    name,
                    state,
                    methods,
                    writer,
                } => {
                    if v != VERSION {
                        reject(&writer, &format!("unsupported protocol version {v}"));
                        continue;
                    }
                    if !valid_name(&name) {
                        reject(&writer, "name must match [a-z0-9_-]{1,32}");
                        continue;
                    }
                    if let Some(method) = methods
                        .keys()
                        .find(|method| matches!(method.as_str(), "name" | "alive" | "store"))
                    {
                        reject(&writer, &format!("method {method} is reserved"));
                        continue;
                    }
                    if self.handles.get(&name).is_some_and(|handle| handle.alive) {
                        reject(&writer, &format!("duplicate plugin {name}"));
                        continue;
                    }
                    if let Some(old) = self.handles.remove(&name) {
                        self.conns.remove(&old.conn);
                    }
                    changed = true;
                    self.conns.insert(conn, name.clone());
                    self.handles.insert(
                        name.clone(),
                        Handle {
                            conn,
                            store: Json::Null,
                            alive: true,
                            state,
                            methods,
                            writer,
                            pending: Arc::new(Mutex::new(HashMap::new())),
                            next: Arc::new(AtomicU64::new(1)),
                            requested: Arc::new(Mutex::new(HashSet::new())),
                            pending_subscriptions: Arc::new(Mutex::new(HashSet::new())),
                        },
                    );
                    self.install_one(lua, &name)?;
                    self.write_status();
                }
                Incoming::Event { conn, event } => {
                    if let Some(name) = self.conns.get(&conn) {
                        events.push(Update::Event(name.clone(), event));
                    }
                }
                Incoming::Result {
                    conn,
                    id,
                    ok,
                    result,
                    error,
                } => {
                    let Some(name) = self.conns.get(&conn).cloned() else {
                        continue;
                    };
                    let key = self
                        .handles
                        .get_mut(&name)
                        .and_then(|handle| handle.pending.lock().unwrap().remove(&id));
                    if let Some(key) = key {
                        let called = (|| -> mlua::Result<()> {
                            let callback: Function = lua.registry_value(&key)?;
                            let value = lua_json(lua, &result)?;
                            let error = match error {
                                Some(error) => Value::String(lua.create_string(error)?),
                                None => Value::Nil,
                            };
                            if ok {
                                callback.call::<()>((value, Value::Nil))
                            } else {
                                callback.call::<()>((Value::Nil, error))
                            }
                        })();
                        if let Err(error) = called {
                            log::error!(target: "plugin.callback", "plugin {name} callback failed: {error}");
                        }
                        if let Err(error) = lua.remove_registry_value(key) {
                            log::error!(target: "plugin.callback", "plugin {name} callback cleanup failed: {error}");
                        }
                        changed = true;
                    }
                }
                Incoming::Closed { conn } => {
                    let Some(name) = self.conns.remove(&conn) else {
                        continue;
                    };
                    let pending = {
                        let Some(handle) = self.handles.get_mut(&name) else {
                            continue;
                        };
                        if handle.conn != conn {
                            continue;
                        }
                        handle.alive = false;
                        handle.pending.lock().unwrap().drain().collect::<Vec<_>>()
                    };
                    for (_, key) in pending {
                        let called = (|| -> mlua::Result<()> {
                            let callback: Function = lua.registry_value(&key)?;
                            callback.call::<()>((
                                Value::Nil,
                                Value::String(lua.create_string("plugin disconnected")?),
                            ))
                        })();
                        if let Err(error) = called {
                            log::error!(target: "plugin.callback", "plugin {name} disconnect callback failed: {error}");
                        }
                        if let Err(error) = lua.remove_registry_value(key) {
                            log::error!(target: "plugin.callback", "plugin {name} callback cleanup failed: {error}");
                        }
                    }
                    self.set_alive(lua, &name, false)?;
                    self.write_status();
                    changed = true;
                }
            }
        }
        // Snapshots waiting for the shell are applied after the queue, so a
        // registration is always seen before its first snapshot. A busy
        // extension always shows its newest state.
        let pending = std::mem::take(&mut *self.latest.lock().unwrap());
        for (conn, store) in pending {
            let Some(name) = self.conns.get(&conn).cloned() else {
                continue;
            };
            let Some(handle) = self.handles.get_mut(&name) else {
                continue;
            };
            // An unchanged snapshot needs no redraw.
            if handle.store == store {
                continue;
            }
            handle.store = store;
            changed = true;
            self.refresh_store(lua, &name)?;
        }
        for handle in self.handles.values().filter(|handle| handle.alive) {
            let mut pending = handle.pending_subscriptions.lock().unwrap();
            if !pending.is_empty()
                && send(
                    &handle.writer,
                    &ToPlugin::Subscribe {
                        fields: pending.iter().cloned().collect(),
                    },
                )
            {
                pending.clear();
            }
        }
        Ok((changed, events))
    }

    fn install_one(&self, lua: &Lua, name: &str) -> mlua::Result<()> {
        let Some(handle) = self.handles.get(name) else {
            return Ok(());
        };
        let plugins: Table = lua.globals().get("__riced_plugins")?;
        // Reuse an existing proxy so a value captured before registration stays live.
        let proxy = match plugins.get::<Option<Table>>(name)? {
            Some(proxy) => proxy,
            None => {
                let proxy = lua.create_table()?;
                plugins.set(name, proxy.clone())?;
                proxy
            }
        };
        proxy.set("name", name)?;
        proxy.set("alive", handle.alive)?;
        proxy.set(
            "state",
            lua.create_sequence_from(handle.state.iter().cloned())?,
        )?;
        if let Some(meta) = lua.globals().get::<Option<Table>>("__riced_plugin_meta")? {
            proxy.set_metatable(Some(meta))?;
        }
        let store = match proxy.get::<Option<Table>>("store")? {
            Some(store) => store,
            None => {
                let store = lua.create_table()?;
                proxy.set("store", store.clone())?;
                store
            }
        };
        fill(lua, &store, &handle.store)?;

        // Reading a missing store field subscribes to it; extensions only compute what
        // something actually asks for. The metatable survives store refills.
        let requested = Arc::clone(&handle.requested);
        let pending = Arc::clone(&handle.pending_subscriptions);
        let writer = handle.writer.clone();
        let index = lua.create_function(move |_, (_store, key): (Table, Value)| {
            let Value::String(key) = key else {
                return Ok(Value::Nil);
            };
            let key = key.to_str()?.to_owned();
            if key.is_empty() || key.len() > MAX_FIELD || key.starts_with("__") {
                return Ok(Value::Nil);
            }
            let mut requested = requested.lock().unwrap();
            if requested.insert(key.clone())
                && !send(
                    &writer,
                    &ToPlugin::Subscribe {
                        fields: vec![key.clone()],
                    },
                )
            {
                pending.lock().unwrap().insert(key);
            }
            Ok(Value::Nil)
        })?;
        let meta = lua.create_table()?;
        meta.set("__index", index)?;
        store.set_metatable(Some(meta))?;

        // A reconnecting extension may declare fewer methods than before.
        // Drop proxy functions that the new connection does not provide so Lua
        // does not call a handler bound to the closed writer.
        let stale = proxy
            .clone()
            .pairs::<Value, Value>()
            .collect::<mlua::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(key, value)| match (key, value) {
                (Value::String(key), Value::Function(_)) => {
                    Some(key.to_str().map(|key| key.to_owned()))
                }
                _ => None,
            })
            .collect::<mlua::Result<Vec<String>>>()?
            .into_iter()
            .filter(|key| !handle.methods.contains_key(key))
            .collect::<Vec<_>>();
        for key in stale {
            proxy.raw_set(key.as_str(), Value::Nil)?;
        }

        for method in handle.methods.keys() {
            let writer = handle.writer.clone();
            let pending = handle.pending.clone();
            let next = handle.next.clone();
            let key = method.clone();
            let method = method.clone();
            let plugin = name.to_owned();
            let function = lua.create_function(move |lua, values: Variadic<Value>| {
                call(lua, &plugin, &method, &writer, &pending, &next, values)
            })?;
            proxy.set(key.as_str(), function)?;
        }
        Ok(())
    }

    fn refresh_store(&self, lua: &Lua, name: &str) -> mlua::Result<()> {
        let Some(handle) = self.handles.get(name) else {
            return Ok(());
        };
        let plugins: Table = lua.globals().get("__riced_plugins")?;
        let Some(proxy) = plugins.get::<Option<Table>>(name)? else {
            return Ok(());
        };
        fill(lua, &proxy.get::<Table>("store")?, &handle.store)
    }

    fn set_alive(&self, lua: &Lua, name: &str, alive: bool) -> mlua::Result<()> {
        let plugins: Table = lua.globals().get("__riced_plugins")?;
        if let Some(proxy) = plugins.get::<Option<Table>>(name)? {
            proxy.set("alive", alive)?;
        }
        Ok(())
    }
}

impl Drop for Plugins {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(supervisor) = &mut self.supervisor {
            supervisor.stop();
        }
        if let (Some(socket), Some(id)) = (&self.socket, self.socket_id)
            && let Ok(metadata) = fs::metadata(socket)
            && (metadata.dev(), metadata.ino()) == id
        {
            let _ = fs::remove_file(socket);
        }
    }
}

fn call(
    lua: &Lua,
    plugin: &str,
    method: &str,
    writer: &SyncSender<Vec<u8>>,
    pending: &Pending,
    next: &Arc<AtomicU64>,
    mut values: Variadic<Value>,
) -> mlua::Result<()> {
    let callback = match values.last() {
        Some(Value::Function(_)) => values.pop(),
        _ => None,
    };
    let args = values
        .iter()
        .cloned()
        .map(|value| lua.from_value::<Json>(value))
        .collect::<mlua::Result<Vec<_>>>()?;
    let id = next.fetch_add(1, Ordering::Relaxed);
    let message = ToPlugin::Call {
        id,
        method: method.to_owned(),
        args,
    };
    let mut line =
        serde_json::to_vec(&message).map_err(|error| mlua::Error::runtime(error.to_string()))?;
    line.push(b'\n');
    if line.len() > MAX_LINE {
        return Err(mlua::Error::runtime(
            "plugin call exceeds the 256 KiB line limit",
        ));
    }
    if let Some(callback) = callback {
        let mut pending = pending.lock().unwrap();
        if pending.len() >= PENDING_MAX {
            return Err(mlua::Error::runtime(format!(
                "plugin {plugin} has too many pending calls"
            )));
        }
        pending.insert(id, lua.create_registry_value(callback)?);
    }
    match writer.try_send(line) {
        Ok(()) => Ok(()),
        Err(error) => {
            pending.lock().unwrap().remove(&id);
            let reason = match error {
                TrySendError::Full(_) => "busy",
                TrySendError::Disconnected(_) => "disconnected",
            };
            Err(mlua::Error::runtime(format!("plugin {plugin} is {reason}")))
        }
    }
}

pub(crate) fn lua_json(lua: &Lua, json: &Json) -> mlua::Result<Value> {
    let value = lua.to_value(json)?;
    if let Value::Table(table) = &value {
        clean_nulls(table)?;
    }
    Ok(if value == Value::NULL {
        Value::Nil
    } else {
        value
    })
}

fn fill(lua: &Lua, table: &Table, json: &Json) -> mlua::Result<()> {
    table.clear()?;
    if json.is_null() {
        return Ok(());
    }
    if let Value::Table(source) = lua_json(lua, json)? {
        for pair in source.pairs::<Value, Value>() {
            let (key, value) = pair?;
            table.raw_set(key, value)?;
        }
    }
    Ok(())
}

// mlua serializes JSON null as Value::NULL (light userdata). Lua expects nil,
// and a NULL in an object would otherwise make optional fields truthy.
fn clean_nulls(table: &Table) -> mlua::Result<()> {
    let pairs = table
        .clone()
        .pairs::<Value, Value>()
        .collect::<mlua::Result<Vec<_>>>()?;
    let sequence = !pairs.is_empty()
        && pairs
            .iter()
            .all(|(key, _)| matches!(key, Value::Integer(index) if *index > 0));
    if sequence {
        let length = pairs.len();
        let mut next = 1;
        for (_, value) in pairs {
            if value == Value::NULL {
                continue;
            }
            if let Value::Table(child) = &value {
                clean_nulls(child)?;
            }
            table.raw_set(next, value)?;
            next += 1;
        }
        for index in next..=length {
            table.raw_set(index, Value::Nil)?;
        }
    } else {
        for (key, value) in pairs {
            if value == Value::NULL {
                table.raw_set(key, Value::Nil)?;
            } else if let Value::Table(child) = &value {
                clean_nulls(child)?;
            }
        }
    }
    Ok(())
}

fn send(writer: &SyncSender<Vec<u8>>, message: &ToPlugin) -> bool {
    let Ok(mut line) = serde_json::to_vec(message) else {
        return false;
    };
    line.push(b'\n');
    if line.len() > MAX_LINE {
        return false;
    }
    writer.try_send(line).is_ok()
}

fn reject(writer: &SyncSender<Vec<u8>>, error: &str) {
    let _ = send(
        writer,
        &ToPlugin::Error {
            error: error.to_owned(),
        },
    );
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
}

fn listen(socket: &Path) -> io::Result<(Receiver<Incoming>, Arc<AtomicBool>, fs::File, Latest)> {
    let parent = socket
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket path has no parent"))?;
    fs::create_dir_all(parent)?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    let profile = socket
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid profile socket name")
        })?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(format!("{profile}.lock")))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{} is already in use", socket.display()),
            ));
        }
        Err(fs::TryLockError::Error(error)) => return Err(error),
    }
    if UnixStream::connect(socket).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("{} is already in use", socket.display()),
        ));
    }
    match fs::remove_file(socket) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // Discard requests for the previous instance before clients can connect.
    if let Some(parent) = socket.parent() {
        match fs::remove_dir_all(parent.join("ipc").join(profile)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match fs::remove_file(parent.join(format!("{profile}.profile"))) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // A previous run's PID and uptime must not survive this one.
        match fs::remove_file(parent.join(format!("{profile}.status"))) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let (tx, rx) = mpsc::sync_channel(QUEUE);
    let latest: Latest = Arc::new(Mutex::new(HashMap::new()));
    let thread_latest = Arc::clone(&latest);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let active = Arc::new(AtomicUsize::new(0));
    thread::Builder::new()
        .name("riced-plugins".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut next = 1u64;
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if active.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
                            active.fetch_sub(1, Ordering::Relaxed);
                            log::warn!(
                                target: "extension.connections",
                                "refused an extension connection: {MAX_CONNECTIONS} already open"
                            );
                            continue;
                        }
                        let id = next;
                        next += 1;
                        let tx = tx.clone();
                        let stop = thread_stop.clone();
                        let latest = Arc::clone(&thread_latest);
                        let guard = ConnectionGuard(Arc::clone(&active));
                        let _ = thread::Builder::new()
                            .name(format!("riced-plugin-{id}"))
                            .stack_size(256 * 1024)
                            .spawn(move || {
                                let _guard = guard;
                                read_conn(stream, id, tx, stop, latest);
                            });
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break,
                }
            }
        })?;
    Ok((rx, stop, lock, latest))
}

struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn read_conn(
    stream: UnixStream,
    id: u64,
    tx: SyncSender<Incoming>,
    stop: Arc<AtomicBool>,
    latest: Latest,
) {
    let mut reader = BufReader::new(stream);
    let writer = match reader.get_ref().try_clone() {
        Ok(writer) => writer,
        Err(_) => return,
    };
    let (out_tx, out_rx) = mpsc::sync_channel::<Vec<u8>>(OUT_QUEUE);
    if thread::Builder::new()
        .name(format!("riced-plugin-{id}-writer"))
        .stack_size(128 * 1024)
        .spawn(move || write_conn(writer, out_rx))
        .is_err()
    {
        return;
    }
    let mut line = Vec::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match riced_extension_sdk::protocol::read_line(&mut reader, &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let message = match serde_json::from_slice::<ToHost>(&line) {
            Ok(message) => message,
            Err(error) => {
                log::warn!(target: "extension.decode", "bad extension message: {error}");
                continue;
            }
        };
        let message = match message {
            ToHost::Register {
                v,
                name,
                state,
                methods,
                pid: _,
            } => Incoming::Register {
                conn: id,
                v,
                name,
                state,
                methods,
                writer: out_tx.clone(),
            },
            // A snapshot replaces the previous one entirely, so it goes into
            // the latest-state slot instead of the message queue. The shell
            // reads it on its next poll; nothing is lost when an extension
            // publishes faster than the shell polls.
            ToHost::State { store } => {
                latest.lock().unwrap().insert(id, store);
                continue;
            }
            ToHost::Event { event } => Incoming::Event { conn: id, event },
            ToHost::Result {
                id: call_id,
                ok,
                result,
                error,
            } => Incoming::Result {
                conn: id,
                id: call_id,
                ok,
                result,
                error,
            },
        };
        if !deliver(&tx, message) {
            break;
        }
    }
    latest.lock().unwrap().remove(&id);
    let _ = tx.send(Incoming::Closed { conn: id });
}

/// Queues one message without ever losing a correlated reply.
///
/// Events are droppable: the store snapshot already keeps only the newest
/// state, so losing an event under load costs nothing that is not stale.
/// Results, registrations and closes must arrive, or a Lua callback stays
/// pending forever; retrying with a blocking send applies backpressure to the
/// socket reader instead.
fn deliver(tx: &SyncSender<Incoming>, message: Incoming) -> bool {
    match tx.try_send(message) {
        Ok(()) => true,
        Err(TrySendError::Full(message)) => match &message {
            Incoming::Event { .. } => {
                log::warn!(target: "extension.backpressure", "one extension event was dropped; the shell is reading slower than the extension sends");
                true
            }
            _ => tx.send(message).is_ok(),
        },
        Err(TrySendError::Disconnected(_)) => false,
    }
}

fn write_conn(mut stream: UnixStream, messages: Receiver<Vec<u8>>) {
    for message in messages {
        if stream.write_all(&message).is_err() {
            break;
        }
    }
}

struct Supervisor {
    dir: PathBuf,
    socket: PathBuf,
    profile: OsString,
    profile_dir: PathBuf,
    children: HashMap<PathBuf, ChildEntry>,
    last_scan: Instant,
    last_fingerprint: Instant,
}

struct ChildEntry {
    child: Option<Child>,
    failures: u32,
    started: Instant,
    restart_at: Option<Instant>,
    fingerprint: Option<(SystemTime, u64)>,
    // The extension rejected its configuration; leave it stopped until the
    // executable changes instead of restarting it forever.
    permanent: bool,
}

fn fingerprint(path: &Path) -> Option<(SystemTime, u64)> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

fn restart_delay(failures: u32) -> Duration {
    (RESTART_DELAY * (1 << failures.min(5))).min(MAX_RESTART_DELAY)
}

fn reset_failures(failures: u32, lifetime: Duration) -> u32 {
    if lifetime < MAX_RESTART_DELAY {
        failures.saturating_add(1)
    } else {
        0
    }
}

impl Supervisor {
    fn new(dir: PathBuf, socket: PathBuf, profile: OsString, profile_dir: PathBuf) -> Self {
        Self {
            dir,
            socket,
            profile,
            profile_dir,
            children: HashMap::new(),
            last_scan: Instant::now() - SCAN_EVERY,
            last_fingerprint: Instant::now() - FINGERPRINT_EVERY,
        }
    }

    fn poll(&mut self) {
        let now = Instant::now();
        // Stat each extension once a second, not on every 100 ms poll.
        let fingerprint_due = now.duration_since(self.last_fingerprint) >= FINGERPRINT_EVERY;
        if fingerprint_due {
            self.last_fingerprint = now;
        }
        let mut removed = Vec::new();
        let mut restart = Vec::new();
        for (path, entry) in &mut self.children {
            if fingerprint_due {
                if !path.exists() {
                    if let Some(mut child) = entry.child.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    removed.push(path.clone());
                    continue;
                }
                let current = fingerprint(path);
                if current != entry.fingerprint {
                    entry.fingerprint = current;
                    entry.failures = 0;
                    entry.permanent = false;
                    if entry.child.is_none() {
                        entry.restart_at = Some(now);
                    }
                }
            }
            let mut permanent = false;
            let exited = match entry.child.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => {
                        log::warn!(target: "extension.exited", "extension {} exited ({status})", path.display());
                        permanent = status.code() == Some(riced_extension_sdk::EXIT_CONFIG);
                        entry.child = None;
                        true
                    }
                    Ok(None) => false,
                    Err(error) => {
                        log::error!(target: "extension.poll", "cannot poll extension {}: {error}", path.display());
                        entry.child = None;
                        true
                    }
                },
                None => false,
            };
            if permanent {
                log::error!(
                    target: "extension.rejected",
                    "extension {} rejected its configuration; fix it or remove the file",
                    path.display()
                );
                entry.permanent = true;
                entry.restart_at = None;
            } else if exited {
                // A child that outlived the full backoff proved itself; a
                // shorter lifetime keeps the failure count climbing.
                entry.failures = reset_failures(entry.failures, entry.started.elapsed());
                entry.restart_at = Some(now + restart_delay(entry.failures));
            }
            if !entry.permanent
                && entry.child.is_none()
                && entry.restart_at.is_some_and(|at| now >= at)
            {
                restart.push(path.clone());
            }
        }
        for path in removed {
            self.children.remove(&path);
        }
        for path in restart {
            self.spawn(&path);
        }
        if now.duration_since(self.last_scan) >= SCAN_EVERY {
            self.last_scan = now;
            let new = scan(&self.dir)
                .into_iter()
                .filter(|path| !self.children.contains_key(path))
                .collect::<Vec<_>>();
            for path in new {
                self.children.insert(
                    path.clone(),
                    ChildEntry {
                        child: None,
                        failures: 0,
                        started: now,
                        restart_at: None,
                        fingerprint: fingerprint(&path),
                        permanent: false,
                    },
                );
                self.spawn(&path);
            }
        }
    }

    fn spawn(&mut self, path: &Path) {
        let Some(entry) = self.children.get_mut(path) else {
            return;
        };
        let result = Command::new(path)
            .current_dir(path.parent().unwrap_or(Path::new(".")))
            .env("RICED_SOCKET", &self.socket)
            .env("RICED_PROFILE", &self.profile)
            .env("RICED_PROFILE_DIR", &self.profile_dir)
            .stderr(Stdio::piped())
            .spawn();
        match result {
            Ok(mut child) => {
                if let Some(stderr) = child.stderr.take() {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    let _ = thread::Builder::new()
                        .name(format!("riced-log-{name}"))
                        .stack_size(128 * 1024)
                        .spawn(move || {
                            forward_stderr(BufReader::new(stderr), |target, message| {
                                crate::logs::external(target, message);
                            });
                        });
                }
                log::info!(target: "extension.started", "started extension {}", path.display());
                entry.child = Some(child);
                entry.started = Instant::now();
                entry.restart_at = None;
            }
            Err(error) => {
                entry.failures = entry.failures.saturating_add(1);
                entry.restart_at = Some(Instant::now() + restart_delay(entry.failures));
                log::error!(target: "extension.start", "cannot start extension {}: {error}", path.display());
            }
        }
    }

    fn stop(&mut self) {
        for entry in self.children.values_mut() {
            if let Some(mut child) = entry.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        self.children.clear();
    }
}

fn forward_stderr(mut reader: impl BufRead, mut forward: impl FnMut(&str, &str)) {
    let mut line = Vec::new();
    loop {
        line.clear();
        // A line over the protocol limit is forwarded as several bounded records.
        match (&mut reader)
            .take(MAX_LINE as u64)
            .read_until(b'\n', &mut line)
        {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&line);
        let (target, message) = extension_line(line.trim_end_matches(['\r', '\n']));
        forward(target, message);
    }
}

fn extension_line(line: &str) -> (&str, &str) {
    line.strip_prefix('[')
        .and_then(|line| line.split_once("]: "))
        .unwrap_or(("extension", line))
}

fn scan(dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return paths;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if executable(&path) {
            paths.push(path);
        } else if path.is_dir()
            && let Ok(inner) = fs::read_dir(&path)
        {
            for entry in inner.flatten() {
                let path = entry.path();
                if executable(&path) {
                    paths.push(path);
                }
            }
        }
    }
    paths.sort();
    paths
}

fn executable(path: &Path) -> bool {
    // Only extension binaries are launched; a helper or Lua companion that
    // happens to be executable must not become a supervised process.
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("riced-"))
        && fs::metadata(path)
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(test)]
pub(crate) fn audit_ready() -> (std::rc::Rc<std::cell::RefCell<Plugins>>, impl FnOnce()) {
    let (tx, rx) = mpsc::sync_channel(16);
    let (writer, calls) = mpsc::sync_channel(16);
    tx.send(Incoming::Register {
        conn: 1,
        v: VERSION,
        name: "demo".into(),
        state: Vec::new(),
        methods: HashMap::from([("query".into(), MethodSpec::default())]),
        writer,
    })
    .unwrap();
    let mut plugins = Plugins::test(rx);
    let lua = Lua::new();
    crate::lua::load(&lua).unwrap();
    plugins.install(&lua).unwrap();
    plugins.poll(&lua).unwrap();
    (
        std::rc::Rc::new(std::cell::RefCell::new(plugins)),
        move || {
            let line = calls.recv_timeout(Duration::from_secs(1)).unwrap();
            let ToPlugin::Call { id, .. } = serde_json::from_slice(&line).unwrap() else {
                panic!("expected plugin call");
            };
            tx.send(Incoming::Result {
                conn: 1,
                id,
                ok: true,
                result: Json::Null,
                error: None,
            })
            .unwrap();
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_writes_status_without_extensions() {
        let root = std::env::temp_dir().join(format!(
            "riced-plugins-status-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let profile = root.join("profile");
        let runtime = root.join("riced");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("shell.lua"), "return 1").unwrap();
        let plugins = Plugins::start_at(&profile.join("shell.lua"), runtime.clone()).unwrap();
        let profile_id = crate::ipc::profile_id(&profile).unwrap();
        let status = fs::read_to_string(runtime.join(format!("{profile_id}.status"))).unwrap();
        let document: Json = serde_json::from_str(&status).unwrap();
        assert_eq!(document["pid"], Json::from(std::process::id()));
        assert!(document["uptime_s"].as_u64().unwrap() < 5);
        assert_eq!(document["extensions"], Json::Object(Default::default()));
        drop(plugins);
        let _ = fs::remove_dir_all(root);
    }

    fn setup() -> (SyncSender<Incoming>, Plugins, Lua) {
        let (tx, rx) = mpsc::sync_channel(16);
        let mut plugins = Plugins::test(rx);
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        plugins.install(&lua).unwrap();
        (tx, plugins, lua)
    }

    fn register(tx: &SyncSender<Incoming>, methods: &[&str]) -> Receiver<Vec<u8>> {
        let (writer, calls) = mpsc::sync_channel(OUT_QUEUE);
        let methods = methods
            .iter()
            .map(|name| ((*name).to_owned(), MethodSpec::default()))
            .collect();
        tx.send(Incoming::Register {
            conn: 1,
            v: VERSION,
            name: "demo".to_owned(),
            state: Vec::new(),
            methods,
            writer,
        })
        .unwrap();
        calls
    }

    /// Queues a store snapshot the way the socket reader does.
    fn publish(plugins: &Plugins, conn: u64, store: serde_json::Value) {
        plugins.latest.lock().unwrap().insert(conn, store);
    }

    #[test]
    fn exposes_advertised_state_keys_on_the_proxy() {
        let (tx, mut plugins, lua) = setup();
        let (writer, _calls) = mpsc::sync_channel(16);
        tx.send(Incoming::Register {
            conn: 1,
            v: VERSION,
            name: "demo".to_owned(),
            state: vec!["battery".into(), "load".into()],
            methods: HashMap::new(),
            writer,
        })
        .unwrap();
        plugins.poll(&lua).unwrap();

        let proxy: Table = lua
            .globals()
            .get::<Table>("__riced_plugins")
            .unwrap()
            .get("demo")
            .unwrap();
        assert_eq!(
            proxy.get::<Vec<String>>("state").unwrap(),
            vec!["battery", "load"]
        );
    }

    #[test]
    fn publishes_state_and_preserves_table_identity() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &[]);
        plugins.poll(&lua).unwrap();
        let first: Table = lua
            .globals()
            .get::<Table>("__riced_plugins")
            .unwrap()
            .get("demo")
            .unwrap();

        publish(&plugins, 1, serde_json::json!({"value": 2}));
        let (changed, _) = plugins.poll(&lua).unwrap();

        assert!(changed);
        assert_eq!(
            first
                .get::<Table>("store")
                .unwrap()
                .get::<u32>("value")
                .unwrap(),
            2
        );
        assert_eq!(
            lua.load("return riced.plugin('demo').value")
                .eval::<u32>()
                .unwrap(),
            2
        );
    }

    #[test]
    fn a_busy_extension_keeps_only_its_newest_snapshot() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &[]);
        plugins.poll(&lua).unwrap();
        // A snapshot published before the registration is seen still lands.
        publish(&plugins, 1, serde_json::json!({"value": 1}));
        plugins.poll(&lua).unwrap();
        // Many snapshots in a row collapse into the newest one.
        for value in 2..100 {
            publish(&plugins, 1, serde_json::json!({"value": value}));
        }
        plugins.poll(&lua).unwrap();
        assert_eq!(
            lua.load("return riced.plugin('demo').value")
                .eval::<u32>()
                .unwrap(),
            99
        );
    }

    #[test]
    fn method_call_reaches_the_extension_with_arguments() {
        let (tx, mut plugins, lua) = setup();
        let calls = register(&tx, &["focus"]);
        plugins.poll(&lua).unwrap();
        lua.load("riced.plugins('demo').focus('two', 3)")
            .exec()
            .unwrap();

        let line = calls.recv_timeout(Duration::from_secs(1)).unwrap();
        let message: ToPlugin = serde_json::from_slice(&line).unwrap();
        match message {
            ToPlugin::Call { method, args, .. } => {
                assert_eq!(method, "focus");
                assert_eq!(args, vec![serde_json::json!("two"), serde_json::json!(3)]);
            }
            _ => panic!("expected call"),
        }
    }

    #[test]
    fn null_store_fields_become_nil_and_arrays_compact() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &[]);
        plugins.poll(&lua).unwrap();
        publish(
            &plugins,
            1,
            serde_json::json!({
                "tray_menu": null,
                "tray": [{"id": "item", "menu": null, "icon_theme_path": null}],
                "items": [null, 1, null, 2]
            }),
        );
        plugins.poll(&lua).unwrap();
        let result: (String, String, usize, u32, u32) = lua
            .load(
                r#"
                local dbus = riced.plugins('demo')
                assert(dbus.tray_menu == nil)
                assert(dbus.tray[1].menu == nil)
                assert(dbus.tray[1].icon_theme_path == nil)
                assert(#dbus.items == 2)
                return type(dbus.tray_menu), type(dbus.tray[1].menu), #dbus.items, dbus.items[1], dbus.items[2]
            "#,
            )
            .eval()
            .unwrap();
        assert_eq!(result, ("nil".into(), "nil".into(), 2, 1, 2));
    }

    #[test]
    fn reading_a_store_field_subscribes_once() {
        let (tx, mut plugins, lua) = setup();
        let calls = register(&tx, &[]);
        plugins.poll(&lua).unwrap();

        lua.load("return riced.plugins('demo').store.cpu")
            .exec()
            .unwrap();
        let line = calls.recv_timeout(Duration::from_secs(1)).unwrap();
        match serde_json::from_slice::<ToPlugin>(&line).unwrap() {
            ToPlugin::Subscribe { fields } => assert_eq!(fields, ["cpu"]),
            _ => panic!("expected subscribe"),
        }

        lua.load("return riced.plugins('demo').store.cpu")
            .exec()
            .unwrap();
        assert!(calls.try_recv().is_err());
    }

    #[test]
    fn full_queue_retries_a_store_subscription() {
        let (tx, mut plugins, lua) = setup();
        let calls = register(&tx, &["noop"]);
        plugins.poll(&lua).unwrap();

        for _ in 0..OUT_QUEUE {
            lua.load("riced.plugins('demo').noop()").exec().unwrap();
        }
        lua.load("return riced.plugins('demo').store.cpu")
            .exec()
            .unwrap();
        assert!(
            plugins
                .handles
                .get("demo")
                .unwrap()
                .requested
                .lock()
                .unwrap()
                .contains("cpu")
        );

        for _ in 0..OUT_QUEUE {
            calls.try_recv().unwrap();
        }
        plugins.poll(&lua).unwrap();
        let line = calls.recv_timeout(Duration::from_secs(1)).unwrap();
        match serde_json::from_slice::<ToPlugin>(&line).unwrap() {
            ToPlugin::Subscribe { fields } => assert_eq!(fields, ["cpu"]),
            _ => panic!("expected subscribe"),
        }
    }

    #[test]
    fn full_queue_drops_events_but_never_results() {
        let (tx, rx) = mpsc::sync_channel(1);
        assert!(deliver(
            &tx,
            Incoming::Event {
                conn: 1,
                event: Json::Null,
            }
        ));
        // The queue is full; the event is dropped without blocking.
        assert!(deliver(
            &tx,
            Incoming::Event {
                conn: 1,
                event: Json::Null,
            }
        ));

        // A result blocks until there is room instead of disappearing.
        let sender = tx.clone();
        let handle = thread::spawn(move || {
            deliver(
                &sender,
                Incoming::Result {
                    conn: 1,
                    id: 7,
                    ok: true,
                    result: Json::Null,
                    error: None,
                },
            )
        });
        assert!(matches!(rx.recv().unwrap(), Incoming::Event { .. }));
        match rx.recv().unwrap() {
            Incoming::Result { id, .. } => assert_eq!(id, 7),
            _ => panic!("expected the result"),
        }
        assert!(handle.join().unwrap());
    }

    #[test]
    fn disconnected_calls_report_failure() {
        let (tx, mut plugins, lua) = setup();
        let calls = register(&tx, &["query"]);
        plugins.poll(&lua).unwrap();
        tx.send(Incoming::Closed { conn: 1 }).unwrap();
        plugins.poll(&lua).unwrap();
        drop(calls);
        assert!(
            lua.load("riced.plugins('demo').query(function() end)")
                .exec()
                .is_err()
        );
    }

    #[test]
    fn failed_argument_conversion_releases_the_callback_slot() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &["query"]);
        plugins.poll(&lua).unwrap();
        assert!(
            lua.load("riced.plugins('demo').query(function() end, function() end)")
                .exec()
                .is_err()
        );
        assert!(plugins.handles["demo"].pending.lock().unwrap().is_empty());
    }

    #[test]
    fn restarts_with_capped_backoff() {
        assert_eq!(restart_delay(0), Duration::from_secs(1));
        assert_eq!(restart_delay(1), Duration::from_secs(2));
        assert_eq!(restart_delay(5), MAX_RESTART_DELAY);
        assert_eq!(restart_delay(99), MAX_RESTART_DELAY);
    }

    #[test]
    fn failures_reset_only_after_a_full_backoff_lifetime() {
        assert_eq!(reset_failures(3, RESTART_DELAY), 4);
        assert_eq!(reset_failures(3, RESTART_DELAY * 2), 4);
        assert_eq!(
            reset_failures(3, MAX_RESTART_DELAY - Duration::from_nanos(1)),
            4
        );
        assert_eq!(reset_failures(3, MAX_RESTART_DELAY), 0);
        assert_eq!(reset_failures(0, MAX_RESTART_DELAY), 0);
    }

    #[test]
    fn result_invokes_the_lua_callback() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &["query"]);
        plugins.poll(&lua).unwrap();
        tx.send(Incoming::Result {
            conn: 1,
            id: 1,
            ok: true,
            result: serde_json::json!({"answer": 42}),
            error: None,
        })
        .ok();
        lua.load(
            "answer = nil; riced.plugins('demo').query(function(result) answer = result.answer end)",
        )
        .exec()
        .unwrap();
        plugins.poll(&lua).unwrap();

        assert_eq!(lua.globals().get::<u32>("answer").unwrap(), 42);
    }

    #[test]
    fn null_method_results_are_nil() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &["query"]);
        plugins.poll(&lua).unwrap();
        tx.send(Incoming::Result {
            conn: 1,
            id: 1,
            ok: true,
            result: Json::Null,
            error: None,
        })
        .unwrap();
        lua.load(
            "seen = nil; riced.plugins('demo').query(function(result, error) seen = result == nil and error == nil end)",
        )
        .exec()
        .unwrap();
        plugins.poll(&lua).unwrap();
        assert!(lua.globals().get::<bool>("seen").unwrap());
    }

    #[test]
    fn lucide_companion_handles_async_results_errors_and_reconnection() {
        let (tx, mut plugins, lua) = setup();
        let helper: Table = lua
            .load(include_str!("../extensions/lucide/lucide.lua"))
            .eval()
            .unwrap();
        lua.globals().set("lucide", helper).unwrap();
        lua.load("assert(lucide.icon('activity') == nil)")
            .exec()
            .unwrap();

        for conn in [1, 2] {
            let (writer, calls) = mpsc::sync_channel(16);
            tx.send(Incoming::Register {
                conn,
                v: VERSION,
                name: "lucide".into(),
                state: Vec::new(),
                methods: HashMap::from([("resolve".into(), MethodSpec::default())]),
                writer,
            })
            .unwrap();
            assert!(plugins.poll(&lua).unwrap().0);
            lua.load(
                "assert(lucide.icon('activity') == nil); assert(lucide.icon('activity') == nil)",
            )
            .exec()
            .unwrap();
            let ToPlugin::Call { id, method, args } =
                serde_json::from_slice(&calls.try_recv().unwrap()).unwrap()
            else {
                panic!("expected icon lookup");
            };
            assert_eq!(method, "resolve");
            assert_eq!(args, vec![serde_json::json!("activity")]);
            assert!(
                calls.try_recv().is_err(),
                "pending lookups must be deduplicated"
            );

            if conn == 1 {
                tx.send(Incoming::Closed { conn }).unwrap();
                assert!(plugins.poll(&lua).unwrap().0);
                lua.load("assert(lucide.icon('activity') == nil)")
                    .exec()
                    .unwrap();
                continue;
            }
            tx.send(Incoming::Result {
                conn,
                id,
                ok: true,
                result: serde_json::json!({"char": "\u{e038}"}),
                error: None,
            })
            .unwrap();
            assert!(
                plugins.poll(&lua).unwrap().0,
                "resolved icons must trigger redraw"
            );
            lua.load(
                r#"
                assert(lucide.activity == '\u{e038}')
                assert(lucide.icon('activity', { size = 20 }).size == 20)
                assert(lucide.icon('activity').content == '\u{e038}')
                assert(lucide.icon('unknown') == nil)
            "#,
            )
            .exec()
            .unwrap();
            let ToPlugin::Call { id, args, .. } =
                serde_json::from_slice(&calls.try_recv().unwrap()).unwrap()
            else {
                panic!("expected unknown icon lookup");
            };
            assert_eq!(args, vec![serde_json::json!("unknown")]);
            tx.send(Incoming::Result {
                conn,
                id,
                ok: false,
                result: Json::Null,
                error: Some("unknown icon".into()),
            })
            .unwrap();
            plugins.poll(&lua).unwrap();
            lua.load(
                "assert(lucide.icon('unknown') == nil); assert(lucide.icon('unknown') == nil)",
            )
            .exec()
            .unwrap();
            assert!(
                calls.try_recv().is_err(),
                "failed lookups must not loop on redraw"
            );
        }
    }

    #[test]
    fn lucide_companion_retries_send_errors_and_validates_names() {
        let (_, _, lua) = setup();
        lua.load(
            r#"
            local ext = riced.plugins('lucide')
            ext.alive = true
            attempts = 0
            ext.resolve = function()
                attempts = attempts + 1
                error('queue full')
            end
        "#,
        )
        .exec()
        .unwrap();
        let helper: Table = lua
            .load(include_str!("../extensions/lucide/lucide.lua"))
            .eval()
            .unwrap();
        lua.globals().set("lucide", helper).unwrap();
        lua.load(
            r#"
            for _ = 1, 2 do
                local ok, err = pcall(lucide.icon, 'activity')
                assert(not ok and err:find('queue full'))
            end
            assert(attempts == 2)
            for _, name in ipairs({ '', false, 42 }) do
                assert(not pcall(lucide.icon, name))
            end
            assert(not pcall(lucide.icon))
            assert(attempts == 2)
        "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn error_replies_release_callback_slots() {
        let (tx, mut plugins, lua) = setup();
        let calls = register(&tx, &["query"]);
        plugins.poll(&lua).unwrap();
        for _ in 0..=PENDING_MAX {
            lua.load("riced.plugins('demo').query(function(result, error) assert(result == nil and error == 'reply exceeds the 256 KiB line limit'); replies=(replies or 0)+1 end)")
                .exec().unwrap();
            let ToPlugin::Call { id, .. } = serde_json::from_slice(&calls.recv().unwrap()).unwrap()
            else {
                panic!("expected a call");
            };
            tx.send(Incoming::Result {
                conn: 1,
                id,
                ok: false,
                result: Json::Null,
                error: Some("reply exceeds the 256 KiB line limit".into()),
            })
            .unwrap();
            plugins.poll(&lua).unwrap();
            assert!(plugins.handles["demo"].pending.lock().unwrap().is_empty());
        }
        assert_eq!(
            lua.globals().get::<usize>("replies").unwrap(),
            PENDING_MAX + 1
        );
    }

    #[test]
    fn disconnect_keeps_the_store_and_marks_the_proxy_dead() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &[]);
        publish(&plugins, 1, serde_json::json!({"value": 1}));
        plugins.poll(&lua).unwrap();
        tx.send(Incoming::Closed { conn: 1 }).unwrap();
        plugins.poll(&lua).unwrap();

        let proxy: Table = lua
            .globals()
            .get::<Table>("__riced_plugins")
            .unwrap()
            .get("demo")
            .unwrap();
        assert!(!proxy.get::<bool>("alive").unwrap());
        assert_eq!(
            proxy
                .get::<Table>("store")
                .unwrap()
                .get::<u32>("value")
                .unwrap(),
            1
        );
    }

    #[test]
    fn rejects_duplicate_live_names() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &[]);
        plugins.poll(&lua).unwrap();
        let (writer, _) = mpsc::sync_channel(16);
        tx.send(Incoming::Register {
            conn: 2,
            v: VERSION,
            name: "demo".to_owned(),
            state: Vec::new(),
            methods: HashMap::new(),
            writer,
        })
        .unwrap();

        let (changed, _) = plugins.poll(&lua).unwrap();
        assert!(!changed);
        assert_eq!(plugins.handles.len(), 1);
    }

    #[test]
    fn reload_rebuilds_proxies_from_host_snapshots() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &[]);
        publish(&plugins, 1, serde_json::json!({"value": 7}));
        plugins.poll(&lua).unwrap();

        let next = Lua::new();
        crate::lua::load(&next).unwrap();
        plugins.retain_pending(&next);
        plugins.install(&next).unwrap();

        let proxy: Table = next
            .globals()
            .get::<Table>("__riced_plugins")
            .unwrap()
            .get("demo")
            .unwrap();
        assert_eq!(
            proxy
                .get::<Table>("store")
                .unwrap()
                .get::<u32>("value")
                .unwrap(),
            7
        );
    }

    #[test]
    fn socket_delivers_registration_and_state() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "riced-plugins-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let socket = root.join("test.sock");
        let (incoming, _stop, _lock, latest) = listen(&socket).unwrap();
        let mut plugins = Plugins::test(incoming);
        plugins.latest = latest;
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        plugins.install(&lua).unwrap();

        let mut stream = UnixStream::connect(&socket).unwrap();
        stream
            .write_all(
                b"{\"type\":\"register\",\"v\":1,\"name\":\"demo\"}\n\
                  {\"type\":\"state\",\"store\":{\"value\":9}}\n",
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let (changed, _) = plugins.poll(&lua).unwrap();
            if changed {
                break;
            }
            assert!(Instant::now() < deadline, "extension state did not arrive");
            thread::sleep(Duration::from_millis(20));
        }
        let proxy: Table = lua
            .globals()
            .get::<Table>("__riced_plugins")
            .unwrap()
            .get("demo")
            .unwrap();
        assert_eq!(
            proxy
                .get::<Table>("store")
                .unwrap()
                .get::<u32>("value")
                .unwrap(),
            9
        );

        drop(stream);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            plugins.poll(&lua).unwrap();
            if !proxy.get::<bool>("alive").unwrap() {
                break;
            }
            assert!(Instant::now() < deadline, "disconnect was not observed");
            thread::sleep(Duration::from_millis(20));
        }

        _stop.store(true, Ordering::Relaxed);
        drop(plugins);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_fast_extension_over_a_socket_keeps_its_newest_snapshot() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "riced-plugins-fast-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let socket = root.join("test.sock");
        let (incoming, _stop, _lock, latest) = listen(&socket).unwrap();
        let mut plugins = Plugins::test(incoming);
        plugins.latest = latest;
        let lua = Lua::new();
        crate::lua::load(&lua).unwrap();
        plugins.install(&lua).unwrap();

        let mut stream = UnixStream::connect(&socket).unwrap();
        stream
            .write_all(b"{\"type\":\"register\",\"v\":1,\"name\":\"demo\"}\n")
            .unwrap();
        // The extension publishes far more snapshots than the shell reads.
        for value in 0..500u32 {
            stream
                .write_all(
                    format!("{{\"type\":\"state\",\"store\":{{\"value\":{value}}}}}\n").as_bytes(),
                )
                .unwrap();
        }
        stream.flush().unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            plugins.poll(&lua).unwrap();
            let value = lua
                .load("return riced.plugin('demo').value")
                .eval::<Option<u32>>()
                .unwrap();
            if value == Some(499) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the newest snapshot never arrived"
            );
            thread::sleep(Duration::from_millis(20));
        }

        _stop.store(true, Ordering::Relaxed);
        drop(plugins);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn proxy_captured_before_registration_stays_live() {
        let (tx, mut plugins, lua) = setup();
        let early: Table = lua.load("return riced.plugins('demo')").eval().unwrap();
        assert!(!early.get::<bool>("alive").unwrap());

        let _calls = register(&tx, &[]);
        publish(&plugins, 1, serde_json::json!({"value": 5}));
        plugins.poll(&lua).unwrap();

        assert!(early.get::<bool>("alive").unwrap());
        assert_eq!(
            early
                .get::<Table>("store")
                .unwrap()
                .get::<u32>("value")
                .unwrap(),
            5
        );
    }

    #[test]
    fn socket_start_discards_only_its_previous_instances_queue() {
        let root = std::env::temp_dir().join(format!("riced-ipc-restart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let queue = root.join("ipc/test");
        let other = root.join("ipc/other");
        fs::create_dir_all(&queue).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(queue.join("old.ready"), "old command").unwrap();
        fs::write(queue.join("old.tmp"), "partial command").unwrap();
        fs::write(other.join("keep.ready"), "other profile").unwrap();

        let socket = root.join("test.sock");
        // A crashed instance can leave both a socket and queued requests behind.
        drop(UnixListener::bind(&socket).unwrap());
        let (_incoming, stop, _lock, _latest) = listen(&socket).unwrap();
        assert!(!queue.exists());
        assert!(other.join("keep.ready").exists());

        fs::create_dir_all(&queue).unwrap();
        fs::write(queue.join("new.ready"), "new command").unwrap();
        assert_eq!(
            listen(&socket).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        assert!(queue.join("new.ready").exists());

        stop.store(true, Ordering::Relaxed);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn supervisor_spawns_and_removes_extensions() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "riced-supervisor-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("demo")).unwrap();
        let script = root.join("demo/riced-demo");
        fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let companion = root.join("demo/demo.lua");
        fs::write(&companion, "return {}").unwrap();
        fs::set_permissions(&companion, fs::Permissions::from_mode(0o644)).unwrap();
        // An accidental executable helper is not an extension.
        let helper = root.join("demo/helper.sh");
        fs::write(&helper, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(scan(&root), vec![script.clone()]);
        let mut supervisor = Supervisor::new(
            root.clone(),
            root.join("socket"),
            "test".into(),
            root.clone(),
        );

        supervisor.poll();
        assert!(supervisor.children.get(&script).unwrap().child.is_some());

        fs::remove_file(&script).unwrap();
        // Fingerprints are checked once a second; force the next poll due.
        supervisor.last_fingerprint = Instant::now() - FINGERPRINT_EVERY;
        supervisor.poll();
        assert!(!supervisor.children.contains_key(&script));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_rejected_extension_is_not_restarted_until_it_changes() {
        let root =
            std::env::temp_dir().join(format!("riced-supervisor-config-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("demo")).unwrap();
        let script = root.join("demo/riced-demo");
        fs::write(&script, "#!/bin/sh\nexit 78\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let mut supervisor = Supervisor::new(
            root.clone(),
            root.join("socket"),
            "test".into(),
            root.clone(),
        );

        supervisor.poll();
        // Let the child exit, then poll twice: the second poll would restart
        // any non-permanent failure.
        thread::sleep(Duration::from_millis(300));
        supervisor.poll();
        let entry = &supervisor.children[&script];
        assert!(entry.permanent);
        assert!(entry.restart_at.is_none());
        supervisor.poll();
        assert!(supervisor.children[&script].child.is_none());

        supervisor.stop();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn supervisor_picks_up_a_directory_created_after_start() {
        let root =
            std::env::temp_dir().join(format!("riced-supervisor-new-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut supervisor = Supervisor::new(
            root.join("extensions"),
            root.join("socket"),
            "test".into(),
            root.clone(),
        );

        supervisor.poll();
        assert!(supervisor.children.is_empty());

        let script = root.join("extensions/demo/riced-demo");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        supervisor.last_scan = Instant::now() - SCAN_EVERY;
        supervisor.poll();
        assert!(supervisor.children.get(&script).unwrap().child.is_some());

        supervisor.stop();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_reserved_method_names() {
        let (tx, mut plugins, lua) = setup();
        let calls = register(&tx, &["store"]);
        plugins.poll(&lua).unwrap();
        let ToPlugin::Error { error } = serde_json::from_slice(&calls.recv().unwrap()).unwrap()
        else {
            panic!("expected a rejection");
        };
        assert!(error.contains("reserved"));
        assert!(plugins.handles.is_empty());
    }

    #[test]
    fn callback_errors_do_not_skip_other_results_or_leak() {
        let (tx, mut plugins, lua) = setup();
        let calls = register(&tx, &["query"]);
        plugins.poll(&lua).unwrap();
        lua.load(
            r#"
            bad = 0
            good = nil
            riced.plugins('demo').query(function() bad = bad + 1; error('boom') end)
            riced.plugins('demo').query(function(result) good = result end)
            "#,
        )
        .exec()
        .unwrap();
        let ToPlugin::Call { id: bad, .. } =
            serde_json::from_slice(&calls.recv().unwrap()).unwrap()
        else {
            panic!("expected a call");
        };
        let ToPlugin::Call { id: good, .. } =
            serde_json::from_slice(&calls.recv().unwrap()).unwrap()
        else {
            panic!("expected a call");
        };

        tx.send(Incoming::Result {
            conn: 1,
            id: bad,
            ok: true,
            result: serde_json::json!(1),
            error: None,
        })
        .unwrap();
        plugins.poll(&lua).unwrap();
        assert_eq!(lua.globals().get::<u32>("bad").unwrap(), 1);
        assert_eq!(plugins.handles["demo"].pending.lock().unwrap().len(), 1);

        tx.send(Incoming::Result {
            conn: 1,
            id: good,
            ok: true,
            result: serde_json::json!(2),
            error: None,
        })
        .unwrap();
        plugins.poll(&lua).unwrap();
        assert_eq!(lua.globals().get::<u32>("good").unwrap(), 2);
    }

    #[test]
    fn disconnect_callback_errors_do_not_skip_remaining_callbacks() {
        let (tx, mut plugins, lua) = setup();
        let calls = register(&tx, &["query"]);
        plugins.poll(&lua).unwrap();
        lua.load(
            r#"
            bad = 0
            good = nil
            riced.plugins('demo').query(function() bad = bad + 1; error('boom') end)
            riced.plugins('demo').query(function(_, error) good = error end)
            "#,
        )
        .exec()
        .unwrap();
        calls.recv().unwrap();
        calls.recv().unwrap();

        tx.send(Incoming::Closed { conn: 1 }).unwrap();
        plugins.poll(&lua).unwrap();
        assert_eq!(lua.globals().get::<u32>("bad").unwrap(), 1);
        assert_eq!(
            lua.globals().get::<String>("good").unwrap(),
            "plugin disconnected"
        );
        let proxy: Table = lua
            .globals()
            .get::<Table>("__riced_plugins")
            .unwrap()
            .get("demo")
            .unwrap();
        assert!(!proxy.get::<bool>("alive").unwrap());
        assert!(plugins.handles["demo"].pending.lock().unwrap().is_empty());
    }

    #[test]
    fn concurrent_listeners_have_one_owner() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "riced-plugins-lock-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let socket = root.join("test.sock");
        let results = std::thread::scope(|scope| {
            let a = scope.spawn(|| listen(&socket).map(|(_, stop, lock, _latest)| (stop, lock)));
            let b = scope.spawn(|| listen(&socket).map(|(_, stop, lock, _latest)| (stop, lock)));
            [a.join().unwrap(), b.join().unwrap()]
        });
        let mut owners = results
            .into_iter()
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        assert_eq!(owners.len(), 1);
        assert!(
            UnixStream::connect(&socket).is_ok(),
            "the loser must not replace the winner's socket"
        );
        let (stop, _lock) = owners.pop().unwrap();
        stop.store(true, Ordering::Relaxed);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn drop_removes_only_the_socket_it_bound() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "riced-plugins-drop-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let socket = root.join("test.sock");
        let (incoming, stop, lock, latest) = listen(&socket).unwrap();
        let metadata = fs::metadata(&socket).unwrap();
        let plugins = Plugins {
            socket: Some(socket.clone()),
            socket_id: Some((metadata.dev(), metadata.ino())),
            started: Instant::now(),
            last_status: Instant::now(),
            _lock: Some(lock),
            incoming,
            latest,
            conns: HashMap::new(),
            handles: HashMap::new(),
            supervisor: None,
            stop,
        };
        fs::remove_file(&socket).unwrap();
        fs::write(&socket, "replacement").unwrap();
        drop(plugins);
        assert_eq!(fs::read_to_string(&socket).unwrap(), "replacement");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_invalid_names() {
        for name in ["", "Demo", "a/b", "a.b", &"x".repeat(33)] {
            assert!(!valid_name(name), "{name}");
        }
        assert!(valid_name("system"));
        assert!(valid_name("my-plugin_2"));
    }

    #[test]
    fn reconnecting_with_fewer_methods_removes_stale_proxies() {
        let (tx, mut plugins, lua) = setup();
        let _calls = register(&tx, &["query", "close"]);
        plugins.poll(&lua).unwrap();
        assert_eq!(
            lua.load("return type(riced.plugin('demo').close)")
                .eval::<String>()
                .unwrap(),
            "function"
        );

        tx.send(Incoming::Closed { conn: 1 }).unwrap();
        plugins.poll(&lua).unwrap();
        let _calls = register(&tx, &["query"]);
        plugins.poll(&lua).unwrap();

        assert!(
            lua.load("return riced.plugin('demo').close")
                .eval::<Option<Function>>()
                .unwrap()
                .is_none()
        );
        assert_eq!(
            lua.load("return type(riced.plugin('demo').query)")
                .eval::<String>()
                .unwrap(),
            "function"
        );
    }

    #[test]
    fn extension_lines_keep_their_event_target() {
        assert_eq!(
            extension_line("[dbus.connected]: connected"),
            ("dbus.connected", "connected")
        );
        assert_eq!(extension_line("raw warning"), ("extension", "raw warning"));
    }

    #[test]
    fn stderr_forwarding_continues_after_invalid_utf8() {
        let mut lines = Vec::new();
        forward_stderr(&b"first\n\xff bad\nlast\n"[..], |target, message| {
            lines.push((target.to_owned(), message.to_owned()));
        });
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], ("extension".into(), "first".into()));
        assert!(lines[1].1.contains("bad"));
        assert_eq!(lines[2], ("extension".into(), "last".into()));
    }

    #[test]
    fn stderr_lines_are_bounded() {
        let mut input = vec![b'x'; MAX_LINE + 10];
        input.push(b'\n');
        input.extend_from_slice(b"short\n");
        let mut lines = Vec::new();
        forward_stderr(&input[..], |_, message| lines.push(message.to_owned()));
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|line| line.len() <= MAX_LINE));
        assert_eq!(lines.last().unwrap(), "short");
    }

    #[test]
    fn oversized_messages_are_not_sent() {
        let (writer, calls) = mpsc::sync_channel(1);
        assert!(!send(
            &writer,
            &ToPlugin::Subscribe {
                fields: vec!["x".repeat(MAX_LINE)],
            }
        ));
        assert!(calls.try_recv().is_err());
    }

    #[test]
    fn oversized_store_fields_are_ignored() {
        let (tx, mut plugins, lua) = setup();
        let calls = register(&tx, &[]);
        plugins.poll(&lua).unwrap();
        let key = "x".repeat(MAX_FIELD + 1);
        lua.load(format!("return riced.plugins('demo').store[\"{key}\"]"))
            .exec()
            .unwrap();
        assert!(calls.try_recv().is_err());
        assert!(
            plugins
                .handles
                .get("demo")
                .unwrap()
                .requested
                .lock()
                .unwrap()
                .is_empty()
        );
    }
}
