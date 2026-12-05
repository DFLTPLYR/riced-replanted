//! Session D-Bus extension: StatusNotifier tray items, DBusMenu trees, and a notification server.
//!
//! The extension owns `org.kde.StatusNotifierWatcher` when no other watcher is
//! running; otherwise it registers as a host with the existing watcher. It owns
//! `org.freedesktop.Notifications` when no other notification daemon is running.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use riced_extension_sdk::{Plugin, bounded_array, clamp, expand_home, log, protocol::MAX_LINE};
use serde_json::{Value, json};
type ItemInfo = (String, String, Option<String>, String, Option<String>, bool);

use zbus::{
    MatchRule,
    blocking::{Connection, MessageIterator, Proxy},
    fdo::RequestNameFlags,
    interface,
    message::{Header, Type as MessageType},
    zvariant::{OwnedObjectPath, OwnedValue, Value as VariantValue},
};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const WATCHER_IFACE: &str = "org.kde.StatusNotifierWatcher";
const ITEM_IFACE: &str = "org.kde.StatusNotifierItem";
const MENU_IFACE: &str = "com.canonical.dbusmenu";
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const FILE_CHOOSER_IFACE: &str = "org.freedesktop.portal.FileChooser";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const METHOD_TIMEOUT: Duration = Duration::from_secs(1);
const PICKER_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_PICKER_PATH: usize = 4096;
static PICKER_TOKEN: AtomicU64 = AtomicU64::new(1);
const MAX_TEXT: usize = 1024;
const MAX_NAME: usize = 256;
const MAX_ACTIONS: usize = 16;
const MAX_NOTIFICATIONS: usize = 64;
const MAX_TRAY_ITEMS: usize = 64;
const MAX_MENU_DEPTH: usize = 8;
const MAX_MENU_ITEMS: usize = 128;
const MAX_MENU_TEXT: usize = 128;

fn main() -> std::io::Result<()> {
    let model = Arc::new(Mutex::new(Model::default()));

    let activate = Arc::clone(&model);
    let secondary = Arc::clone(&model);
    let menu = Arc::clone(&model);
    let open_menu = Arc::clone(&model);
    let close_menu = Arc::clone(&model);
    let menu_event = Arc::clone(&model);
    let close = Arc::clone(&model);
    let invoke = Arc::clone(&model);
    let notify = Arc::clone(&model);
    let picker = Arc::clone(&model);

    Plugin::new("dbus")
        .state([
            "connected",
            "capabilities",
            "tray",
            "tray_menu",
            "notifications",
        ])
        .method("activate_tray", false, move |args| {
            tray_call(&activate, args, "Activate")
        })
        .method("secondary_activate_tray", false, move |args| {
            tray_call(&secondary, args, "SecondaryActivate")
        })
        .method("context_menu_tray", false, move |args| {
            tray_call(&menu, args, "ContextMenu")
        })
        .method("open_tray_menu", false, move |args| {
            open_tray_menu(&open_menu, args)
        })
        .method("close_tray_menu", false, move |_| {
            close_tray_menu(&close_menu)
        })
        .method("tray_menu_event", false, move |args| {
            tray_menu_event(&menu_event, args)
        })
        .method("close_notification", false, move |args| {
            let id = argument(args, "notification")?;
            close_notification(&close, id)?;
            Ok(Value::Null)
        })
        .method("invoke_notification_action", false, move |args| {
            let id = argument(args, "notification")?;
            let action = args
                .get(1)
                .and_then(Value::as_str)
                .filter(|action| !action.is_empty())
                .ok_or_else(|| "missing notification action".to_owned())?;
            invoke_notification_action(&invoke, id, action)?;
            Ok(Value::Null)
        })
        .method("notify", false, move |args| {
            send_notification(&notify, args)
        })
        .method("pick_file", false, move |args| pick_file(&picker, args))
        .serve(move |context| run(context, model))
}

fn argument(args: &Value, what: &str) -> Result<u32, String> {
    args.get(0)
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| format!("missing {what} id"))
}

/// StatusNotifier items often use an `Id` like `vesktop_status_icon_1` while the
/// installed desktop icon is just `vesktop`. Strip the Electron suffix so an
/// item without `IconName` still resolves through the icon theme.
fn fallback_icon_name(id: &str) -> String {
    let name = id
        .split_once("_status_icon")
        .map_or(id, |(name, _)| name)
        .trim_end_matches(['_', '-']);
    if name.is_empty() {
        id.to_owned()
    } else {
        name.to_ascii_lowercase()
    }
}

fn tray_call(model: &Arc<Mutex<Model>>, args: &Value, method: &str) -> Result<Value, String> {
    let id = args
        .get(0)
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "missing tray item id".to_owned())?;
    let (connection, item) = lookup_tray(model, id)?;
    let proxy = Proxy::new(
        &connection,
        item.bus.as_str(),
        item.path.as_str(),
        ITEM_IFACE,
    )
    .map_err(|error| error.to_string())?;
    proxy
        .call_method(method, &(0i32, 0i32))
        .map_err(|error| error.to_string())?;
    Ok(Value::Null)
}

fn lookup_tray(model: &Arc<Mutex<Model>>, id: &str) -> Result<(Connection, TrayItem), String> {
    let model = model.lock().unwrap();
    let connection = model
        .connection
        .clone()
        .ok_or_else(|| "session bus is not connected".to_owned())?;
    let item = model
        .tray
        .get(id)
        .cloned()
        .ok_or_else(|| format!("unknown tray item: {id}"))?;
    Ok((connection, item))
}

/// True when no open or close happened since the request captured `generation`,
/// and, when given, the same menu id still owns the slot.
fn menu_is_current(model: &Model, generation: u64, id: Option<&str>) -> bool {
    model.tray_menu_generation == generation
        && id.is_none_or(|id| model.tray_menu.as_ref().is_some_and(|menu| menu.id == id))
}

fn open_tray_menu(model: &Arc<Mutex<Model>>, args: &Value) -> Result<Value, String> {
    let id = args
        .get(0)
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "missing tray item id".to_owned())?;
    let generation = {
        let mut model = model.lock().unwrap();
        model.tray_menu_generation = model.tray_menu_generation.wrapping_add(1);
        model.tray_menu_generation
    };
    let (connection, item) = lookup_tray(model, id)?;
    let (revision, items, ids) = fetch_menu(&connection, &item, true)?;
    let mut model = model.lock().unwrap();
    // A close or a newer open during the fetch wins.
    if !menu_is_current(&model, generation, None) {
        return Ok(Value::Null);
    }
    model.tray_menu = Some(TrayMenu {
        id: id.to_owned(),
        revision,
        items,
        ids,
        error: None,
    });
    model.dirty = true;
    Ok(Value::Null)
}

fn close_tray_menu(model: &Arc<Mutex<Model>>) -> Result<Value, String> {
    let mut model = model.lock().unwrap();
    model.tray_menu_generation = model.tray_menu_generation.wrapping_add(1);
    if model.tray_menu.take().is_some() {
        model.dirty = true;
    }
    Ok(Value::Null)
}

fn tray_menu_event(model: &Arc<Mutex<Model>>, args: &Value) -> Result<Value, String> {
    let id = args
        .get(0)
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "missing tray item id".to_owned())?;
    let menu_id = args
        .get(1)
        .and_then(Value::as_i64)
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(|| "missing tray menu item id".to_owned())?;
    let event = args
        .get(2)
        .and_then(Value::as_str)
        .filter(|event| matches!(*event, "clicked" | "opened" | "closed" | "hovered"))
        .ok_or_else(|| "unknown tray menu event".to_owned())?;
    let (connection, item) = lookup_tray(model, id)?;
    {
        let model = model.lock().unwrap();
        let valid = model
            .tray_menu
            .as_ref()
            .is_some_and(|menu| menu.id == id && menu.ids.contains(&menu_id));
        if !valid {
            return Err("unknown tray menu item".to_owned());
        }
    }
    let path = item
        .menu
        .as_deref()
        .ok_or_else(|| "tray item has no menu".to_owned())?;
    let proxy = Proxy::new(&connection, item.bus.as_str(), path, MENU_IFACE)
        .map_err(|error| error.to_string())?;
    if event == "opened" {
        let _: Result<(bool,), _> = proxy.call("AboutToShow", &(menu_id,));
    }
    proxy
        .call::<_, _, ()>("Event", &(menu_id, event, VariantValue::from(0i32), 0u32))
        .map_err(|error| error.to_string())?;
    Ok(Value::Null)
}

type RawLayout = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

fn fetch_menu(
    connection: &Connection,
    item: &TrayItem,
    about_to_show: bool,
) -> Result<(u32, Value, HashSet<i32>), String> {
    let path = item
        .menu
        .as_deref()
        .ok_or_else(|| "tray item has no menu".to_owned())?;
    let proxy = Proxy::new(connection, item.bus.as_str(), path, MENU_IFACE)
        .map_err(|error| error.to_string())?;
    if about_to_show {
        let _: Result<(bool,), _> = proxy.call("AboutToShow", &(0i32,));
    }
    let properties = vec![
        "type",
        "label",
        "enabled",
        "visible",
        "children-display",
        "icon-name",
        "toggle-type",
        "toggle-state",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    let layout =
        proxy.call::<_, _, (u32, RawLayout)>("GetLayout", &(0i32, -1i32, properties.clone()));
    let (revision, layout) = match layout {
        Ok(layout) => layout,
        Err(_) => proxy
            .call::<_, _, (u32, RawLayout)>("GetLayout", &(0i32, 1i32, properties))
            .map_err(|error| error.to_string())?,
    };
    let mut count = 0;
    let mut ids = HashSet::new();
    let root = parse_layout(layout, 0, &mut count, &mut ids)
        .ok_or_else(|| "tray menu is empty or exceeds limits".to_owned())?;
    let items = root
        .get("children")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    Ok((revision, items, ids))
}

fn parse_layout(
    raw: RawLayout,
    depth: usize,
    count: &mut usize,
    ids: &mut HashSet<i32>,
) -> Option<Value> {
    let (id, properties, children) = raw;
    let text = |key: &str| {
        properties
            .get(key)
            .and_then(|value| <&str>::try_from(value).ok())
            .unwrap_or("")
    };
    let flag = |key: &str, default: bool| {
        properties
            .get(key)
            .and_then(|value| bool::try_from(value).ok())
            .unwrap_or(default)
    };
    let number = |key: &str| {
        properties
            .get(key)
            .and_then(|value| i32::try_from(value).ok())
    };
    // Hidden entries are dropped anyway; they must not use up the item budget
    // that visible siblings need.
    if !flag("visible", true) {
        return None;
    }
    if depth > MAX_MENU_DEPTH || *count >= MAX_MENU_ITEMS {
        return None;
    }
    *count += 1;
    ids.insert(id);
    let kind = clamp(text("type"), MAX_MENU_TEXT);
    let kind = if kind.is_empty() {
        "standard".to_owned()
    } else {
        kind
    };
    let label = clamp(text("label"), MAX_MENU_TEXT);
    let icon = clamp(text("icon-name"), MAX_MENU_TEXT);
    let toggle = clamp(text("toggle-type"), MAX_MENU_TEXT);
    let checked = number("toggle-state").unwrap_or(0) == 1;
    let mut items = Vec::new();
    for child in children {
        let Ok(child) = RawLayout::try_from(child) else {
            continue;
        };
        if let Some(value) = parse_layout(child, depth + 1, count, ids) {
            items.push(value);
        }
    }
    let submenu = !items.is_empty() || text("children-display") == "submenu";
    Some(json!({
        "id": id,
        "label": label,
        "enabled": flag("enabled", true),
        "type": kind,
        "icon": if icon.is_empty() { Value::Null } else { json!(icon) },
        "toggle": if toggle.is_empty() { Value::Null } else { json!(toggle) },
        "checked": checked,
        "submenu": submenu,
        "children": items,
    }))
}

fn refresh_tray_menu(connection: &Connection, model: &Arc<Mutex<Model>>) {
    let (id, generation) = {
        let model = model.lock().unwrap();
        let Some(menu) = &model.tray_menu else {
            return;
        };
        (menu.id.clone(), model.tray_menu_generation)
    };
    let item = {
        let model = model.lock().unwrap();
        model.tray.get(&id).cloned()
    };
    let Some(item) = item else {
        let mut model = model.lock().unwrap();
        if menu_is_current(&model, generation, Some(&id)) {
            model.tray_menu = None;
            model.dirty = true;
        }
        return;
    };
    match fetch_menu(connection, &item, false) {
        Ok((revision, items, ids)) => {
            let mut model = model.lock().unwrap();
            if !menu_is_current(&model, generation, Some(&id)) {
                return;
            }
            let changed = model.tray_menu.as_ref().is_none_or(|menu| {
                menu.revision != revision || menu.items != items || menu.error.is_some()
            });
            if changed {
                model.tray_menu = Some(TrayMenu {
                    id,
                    revision,
                    items,
                    ids,
                    error: None,
                });
                model.dirty = true;
            }
        }
        Err(error) => {
            let mut model = model.lock().unwrap();
            if model.tray_menu_generation == generation
                && let Some(menu) = &mut model.tray_menu
                && menu.id == id
                && menu.error.as_deref() != Some(error.as_str())
            {
                menu.error = Some(error);
                model.dirty = true;
            }
        }
    }
}

fn close_notification(model: &Arc<Mutex<Model>>, id: u32) -> Result<(), String> {
    let mut model = model.lock().unwrap();
    if model.notifications.remove(&id).is_some() {
        model.signals.push(Signal::Closed(id, 2));
        model.dirty = true;
    }
    Ok(())
}

fn invoke_notification_action(
    model: &Arc<Mutex<Model>>,
    id: u32,
    action: &str,
) -> Result<(), String> {
    let mut model = model.lock().unwrap();
    let Some(notification) = model.notifications.get(&id) else {
        return Err(format!("unknown notification: {id}"));
    };
    if !notification.actions.iter().any(|(key, _)| key == action) {
        return Err(format!("unknown notification action: {action}"));
    }
    model.notifications.remove(&id);
    model.signals.push(Signal::Action(id, action.to_owned()));
    model.signals.push(Signal::Closed(id, 2));
    model.dirty = true;
    Ok(())
}

/// A validated request built from the `notify` options table.
struct Notice {
    app_name: String,
    icon: String,
    summary: String,
    body: String,
    timeout: i32,
    urgency: u8,
}

fn notice(options: &Value) -> Result<Notice, String> {
    let options = options
        .as_object()
        .ok_or_else(|| "notification options must be a table".to_owned())?;
    if let Some(key) = options.keys().find(|key| {
        !matches!(
            key.as_str(),
            "summary" | "body" | "app_name" | "icon" | "timeout" | "urgency"
        )
    }) {
        return Err(format!("unsupported notification option: {key}"));
    }
    let text = |key: &str, max: usize, default: &str| match options.get(key) {
        None | Some(Value::Null) => Ok(default.to_owned()),
        Some(Value::String(value)) => Ok(clamp(value, max)),
        Some(_) => Err(format!("notification {key} must be a string")),
    };
    let summary = text("summary", MAX_TEXT, "")?;
    if summary.is_empty() {
        return Err("notification summary must be a nonempty string".to_owned());
    }
    let timeout = match options.get("timeout") {
        None | Some(Value::Null) => 5_000,
        Some(value) => value
            .as_u64()
            .filter(|ms| *ms <= 60_000)
            .and_then(|ms| i32::try_from(ms).ok())
            .ok_or_else(|| {
                "notification timeout must be a whole number from 0 to 60000 milliseconds"
                    .to_owned()
            })?,
    };
    let urgency = match options.get("urgency") {
        None | Some(Value::Null) => 1,
        Some(Value::String(value)) => match value.as_str() {
            "low" => 0,
            "normal" => 1,
            "critical" => 2,
            _ => return Err("notification urgency must be low, normal, or critical".to_owned()),
        },
        Some(_) => return Err("notification urgency must be a string".to_owned()),
    };
    Ok(Notice {
        app_name: text("app_name", MAX_NAME, "riced")?,
        icon: text("icon", MAX_NAME, "")?,
        summary,
        body: text("body", MAX_TEXT, "")?,
        timeout,
        urgency,
    })
}

/// Sends a desktop notification through whichever daemon owns
/// `org.freedesktop.Notifications`; when this extension owns the name the
/// request lands in its own store instead of a popup.
fn send_notification(model: &Arc<Mutex<Model>>, args: &Value) -> Result<Value, String> {
    let notice = notice(
        args.get(0)
            .ok_or_else(|| "missing notification options".to_owned())?,
    )?;
    let connection = model
        .lock()
        .unwrap()
        .connection
        .clone()
        .ok_or_else(|| "session bus is not connected".to_owned())?;
    let proxy = Proxy::new(
        &connection,
        NOTIFICATIONS,
        NOTIFICATIONS_PATH,
        NOTIFICATIONS,
    )
    .map_err(|error| error.to_string())?;
    let mut hints: HashMap<String, VariantValue<'static>> = HashMap::new();
    hints.insert("urgency".into(), VariantValue::from(notice.urgency));
    let id: u32 = proxy
        .call(
            "Notify",
            &(
                notice.app_name,
                0u32,
                notice.icon,
                notice.summary,
                notice.body,
                Vec::<String>::new(),
                hints,
                notice.timeout,
            ),
        )
        .map_err(|error| format!("notification failed: {error}"))?;
    Ok(json!(id))
}

/// Opens the desktop file chooser. Returns the selected absolute paths; a user
/// cancel or a dismissed dialog is an error so callers can tell it from success.
fn pick_file(model: &Arc<Mutex<Model>>, args: &Value) -> Result<Value, String> {
    let connection = {
        let model = model.lock().unwrap();
        model
            .connection
            .clone()
            .ok_or_else(|| "session bus is not connected".to_owned())?
    };
    let mut options = match args.get(0) {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(options)) => options.clone(),
        Some(_) => return Err("pick_file options must be a table".to_owned()),
    };
    if let Some(key) = options
        .keys()
        .find(|key| !matches!(key.as_str(), "title" | "multiple" | "directory" | "path"))
    {
        return Err(format!("unsupported pick_file option: {key}"));
    }
    let flag = |options: &mut serde_json::Map<String, Value>, key: &str, default: bool| {
        options.remove(key).map_or(Ok(default), |value| {
            value
                .as_bool()
                .ok_or_else(|| format!("pick_file {key} must be a boolean"))
        })
    };
    let multiple = flag(&mut options, "multiple", false)?;
    let directory = flag(&mut options, "directory", false)?;
    let title = options
        .remove("title")
        .map(|value| {
            value
                .as_str()
                .filter(|title| title.len() <= MAX_PICKER_PATH)
                .map(str::to_owned)
                .ok_or_else(|| "pick_file title must be a short string".to_owned())
        })
        .transpose()?
        .unwrap_or_default();

    let token = format!(
        "riced_pick_{}",
        PICKER_TOKEN.fetch_add(1, Ordering::Relaxed)
    );
    let mut portal_options: HashMap<String, VariantValue<'static>> = HashMap::new();
    portal_options.insert("handle_token".into(), VariantValue::from(token));
    if multiple {
        portal_options.insert("multiple".into(), VariantValue::from(true));
    }
    if directory {
        portal_options.insert("directory".into(), VariantValue::from(true));
    }
    if let Some(path) = options.remove("path") {
        let path = path
            .as_str()
            .ok_or_else(|| "pick_file path must be a string".to_owned())?;
        let path = expand_home(path);
        if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
            return Err("pick_file path must be an absolute directory".to_owned());
        }
        let mut bytes = path.as_os_str().as_encoded_bytes().to_vec();
        bytes.push(0);
        portal_options.insert("current_folder".into(), VariantValue::from(bytes));
    }

    // Subscribe before OpenFile so a very fast response cannot be missed.
    let responses = response_signals(&connection)?;
    let proxy = Proxy::new(&connection, PORTAL, PORTAL_PATH, FILE_CHOOSER_IFACE)
        .map_err(|error| error.to_string())?;
    let handle: OwnedObjectPath = proxy
        .call("OpenFile", &("", title, portal_options))
        .map_err(|error| format!("cannot open the file chooser: {error}"))?;
    let handle = handle.to_string();
    let (sender, receiver) = mpsc::channel();
    let picked = handle.clone();
    thread::spawn(move || {
        let _ = sender.send(picker_response(responses, &picked));
    });
    match receiver.recv_timeout(PICKER_TIMEOUT) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Dismiss the dialog so the waiting iterator can finish; the
            // cancelled response wakes the thread, whose send then fails and
            // drops the iterator with its match rule.
            // shortcut: a portal that never answers the Close parks the
            // waiter thread until the process exits; upgrade if zbus grows a
            // timed receive for MessageIterator.
            let _ = connection.call_method(
                Some(PORTAL),
                handle.as_str(),
                Some(REQUEST_IFACE),
                "Close",
                &(),
            );
            Err("the file chooser timed out".to_owned())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("the file chooser closed without a response".to_owned())
        }
    }
}

fn picker_response(responses: MessageIterator, handle: &str) -> Result<Value, String> {
    for message in responses {
        let message = message.map_err(|error| error.to_string())?;
        if message.header().path().map(|path| path.as_str()) != Some(handle) {
            continue;
        }
        let (response, mut results) = message
            .body()
            .deserialize::<(u32, HashMap<String, OwnedValue>)>()
            .map_err(|error| format!("cannot read the file chooser response: {error}"))?;
        return match response {
            0 => {
                let uris = results
                    .remove("uris")
                    .and_then(|value| Vec::<String>::try_from(value).ok())
                    .unwrap_or_default();
                if uris.is_empty() {
                    return Err("the file chooser returned nothing".to_owned());
                }
                uris.iter()
                    .map(|uri| file_uri_path(uri))
                    .collect::<Result<Vec<_>, _>>()
                    .map(|paths| json!(paths))
            }
            1 => Err("cancelled".to_owned()),
            code => Err(format!("the file chooser failed (response {code})")),
        };
    }
    Err("the file chooser closed without a response".to_owned())
}

fn response_signals(connection: &Connection) -> Result<MessageIterator, String> {
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(PORTAL)
        .map_err(|error| error.to_string())?
        .interface(REQUEST_IFACE)
        .map_err(|error| error.to_string())?
        .member("Response")
        .map_err(|error| error.to_string())?
        .build();
    MessageIterator::for_match_rule(rule, connection, Some(8)).map_err(|error| error.to_string())
}

/// Converts a `file://` URI from the portal into a local path. Percent escapes
/// are decoded; non-file, remote, and non-UTF-8 URIs are rejected.
fn file_uri_path(uri: &str) -> Result<String, String> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| format!("unsupported URI from the file chooser: {uri}"))?;
    let (authority, path) = rest
        .find('/')
        .map(|index| rest.split_at(index))
        .ok_or_else(|| format!("invalid file URI: {uri}"))?;
    // The portal returns `file:///path` or `file://localhost/path`; any other
    // host names a remote file, not one of ours.
    if !authority.is_empty() && authority != "localhost" {
        return Err(format!("unsupported remote file URI: {uri}"));
    }
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let byte = bytes
                .get(index + 1..index + 3)
                .and_then(|pair| std::str::from_utf8(pair).ok())
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| format!("invalid escape in file URI: {uri}"))?;
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded)
        .map_err(|_| format!("file path is not UTF-8: {uri}"))
        .and_then(|path| {
            // A NUL byte decodes from %00 and would truncate the path later.
            if path.contains('\0') {
                Err(format!("file path contains a NUL byte: {uri}"))
            } else {
                Ok(path)
            }
        })
}

#[derive(Default)]
struct Model {
    connection: Option<Connection>,
    tray: BTreeMap<String, TrayItem>,
    // Consecutive failed property reads per tray key. Kept outside `TrayItem`
    // so a watcher re-insert of a dead item does not reset the count.
    tray_failures: BTreeMap<String, u8>,
    tray_menu: Option<TrayMenu>,
    // Bumped on every open/close so a fetch started earlier cannot install.
    tray_menu_generation: u64,
    notifications: BTreeMap<u32, Notification>,
    next_notification: u32,
    own_watcher: bool,
    tray_available: bool,
    notifications_available: bool,
    dirty: bool,
    signals: Vec<Signal>,
}

#[derive(Clone, Default)]
struct TrayItem {
    bus: String,
    path: String,
    title: String,
    icon: String,
    icon_theme_path: Option<String>,
    status: String,
    menu: Option<String>,
    item_is_menu: bool,
}

#[derive(Clone)]
struct TrayMenu {
    id: String,
    revision: u32,
    items: Value,
    ids: HashSet<i32>,
    error: Option<String>,
}

#[derive(Clone)]
struct Notification {
    id: u32,
    app_name: String,
    app_icon: String,
    summary: String,
    body: String,
    actions: Vec<(String, String)>,
    timeout: u32,
    created: u64,
    expires: Option<Instant>,
}

#[derive(Clone)]
enum Signal {
    Action(u32, String),
    Closed(u32, u32),
}

fn run(context: riced_extension_sdk::Context, model: Arc<Mutex<Model>>) {
    let mut last = empty(false);
    context.publish(last.clone());
    loop {
        if let Err(error) = serve(&context, &model, &mut last) {
            log::warn!(target: "dbus.connection", "{error}");
        }
        {
            let mut model = model.lock().unwrap();
            model.connection = None;
            model.tray.clear();
            model.tray_failures.clear();
            model.tray_menu = None;
            model.notifications.clear();
            model.own_watcher = false;
            model.tray_available = false;
            model.notifications_available = false;
            model.signals.clear();
        }
        if let Some(object) = last.as_object_mut() {
            object.insert("connected".into(), json!(false));
        }
        context.publish(last.clone());
        thread::sleep(Duration::from_secs(1));
    }
}

fn serve(
    context: &riced_extension_sdk::Context,
    model: &Arc<Mutex<Model>>,
    last: &mut Value,
) -> Result<(), Box<dyn Error>> {
    let connection = zbus::blocking::connection::Builder::session()?
        .method_timeout(METHOD_TIMEOUT)
        .build()?;
    {
        let mut model = model.lock().unwrap();
        model.connection = Some(connection.clone());
        model.tray.clear();
        model.tray_failures.clear();
        model.tray_menu = None;
        model.notifications.clear();
        model.dirty = true;
    }
    register_objects(&connection, model)?;
    let (tray, own_watcher) = setup_watcher(&connection, model)?;
    let notifications = setup_notifications(&connection)?;
    {
        let mut model = model.lock().unwrap();
        model.tray_available = tray;
        model.own_watcher = own_watcher;
        model.notifications_available = notifications;
        model.dirty = true;
    }

    thread::scope(|scope| {
        let (stop, stopped) = mpsc::channel::<()>();
        let connection = &connection;
        let mut last_roles = Instant::now();
        // Remote tray clients can time out without delaying notification delivery.
        // Order matters: a slow tray item must not hold up the watcher or the open
        // menu, so the menu and watcher refresh first.
        scope.spawn(move || {
            let mut cycle = 0u64;
            loop {
                let external = !model.lock().unwrap().own_watcher;
                if external {
                    let _ = sync_external_watcher(connection, model);
                }
                refresh_tray_menu(connection, model);
                refresh_tray(connection, model, cycle);
                cycle = cycle.wrapping_add(1);
                if stopped.recv_timeout(Duration::from_millis(500))
                    != Err(mpsc::RecvTimeoutError::Timeout)
                {
                    break;
                }
            }
        });
        while !connection.is_closed() {
            if last_roles.elapsed() >= Duration::from_secs(1) {
                last_roles = Instant::now();
                retry_roles(connection, model);
            }
            expire_notifications(model);
            flush_signals(connection, model);
            publish(context, model, last);
            thread::sleep(Duration::from_millis(100));
        }
        drop(stop);
    });
    Err("session bus disconnected".into())
}

/// Registers the object-server interfaces once; the bus names may be owned later.
fn register_objects(
    connection: &Connection,
    model: &Arc<Mutex<Model>>,
) -> Result<(), Box<dyn Error>> {
    connection.object_server().at(
        WATCHER_PATH,
        Watcher {
            model: Arc::clone(model),
        },
    )?;
    connection.object_server().at(
        NOTIFICATIONS_PATH,
        NotificationsServer {
            model: Arc::clone(model),
        },
    )?;
    Ok(())
}

/// Takes over a free watcher or notification name after the previous owner
/// exits, and notices when another owner replaces one of ours.
fn retry_roles(connection: &Connection, model: &Arc<Mutex<Model>>) {
    let lost_watcher =
        model.lock().unwrap().own_watcher && !owns_name(connection, WATCHER).unwrap_or(true);
    if lost_watcher {
        let mut model = model.lock().unwrap();
        model.own_watcher = false;
        model.tray_available = false;
        model.tray.clear();
        model.tray_failures.clear();
        model.tray_menu = None;
        model.dirty = true;
    }
    let own_watcher = model.lock().unwrap().own_watcher;
    if !own_watcher && (lost_watcher || !name_has_owner(connection, WATCHER).unwrap_or(true)) {
        match setup_watcher(connection, model) {
            Ok((tray, own)) => {
                let mut model = model.lock().unwrap();
                model.tray_available = tray;
                model.own_watcher = own;
                model.dirty = true;
            }
            Err(error) => log::warn!(target: "dbus.watcher", "{error}"),
        }
    }
    let lost_notifications = model.lock().unwrap().notifications_available
        && !owns_name(connection, NOTIFICATIONS).unwrap_or(true);
    if lost_notifications {
        let mut model = model.lock().unwrap();
        model.notifications_available = false;
        model.notifications.clear();
        model.dirty = true;
    }
    let notifications = model.lock().unwrap().notifications_available;
    if !notifications && !name_has_owner(connection, NOTIFICATIONS).unwrap_or(true) {
        match setup_notifications(connection) {
            Ok(true) => {
                let mut model = model.lock().unwrap();
                model.notifications_available = true;
                model.dirty = true;
            }
            Ok(false) => {}
            Err(error) => log::warn!(target: "dbus.notifications", "{error}"),
        }
    }
}

fn setup_watcher(
    connection: &Connection,
    model: &Arc<Mutex<Model>>,
) -> Result<(bool, bool), Box<dyn Error>> {
    if name_has_owner(connection, WATCHER)? {
        register_host(connection);
        sync_external_watcher(connection, model)?;
        return Ok((true, false));
    }

    let flags = RequestNameFlags::DoNotQueue | RequestNameFlags::AllowReplacement;
    let reply = connection.request_name_with_flags(WATCHER, flags)?;
    if matches!(
        reply,
        zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner
    ) {
        Ok((true, true))
    } else {
        register_host(connection);
        sync_external_watcher(connection, model)?;
        Ok((true, false))
    }
}

fn setup_notifications(connection: &Connection) -> Result<bool, Box<dyn Error>> {
    if name_has_owner(connection, NOTIFICATIONS)? {
        return Ok(false);
    }
    let reply =
        connection.request_name_with_flags(NOTIFICATIONS, RequestNameFlags::DoNotQueue.into())?;
    Ok(matches!(
        reply,
        zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner
    ))
}

fn name_has_owner(connection: &Connection, name: &str) -> Result<bool, Box<dyn Error>> {
    let reply = connection.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name),
    )?;
    Ok(reply.body().deserialize()?)
}

/// True when this connection is the current owner of `name`.
fn owns_name(connection: &Connection, name: &str) -> Result<bool, Box<dyn Error>> {
    let Some(unique) = connection.unique_name() else {
        return Ok(false);
    };
    if !name_has_owner(connection, name)? {
        return Ok(false);
    }
    let reply = connection.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &(name),
    )?;
    let owner: String = reply.body().deserialize()?;
    Ok(is_owner(Some(unique.as_str()), &owner))
}

fn is_owner(unique: Option<&str>, owner: &str) -> bool {
    unique == Some(owner)
}

fn register_host(connection: &Connection) {
    let Some(name) = connection.unique_name() else {
        return;
    };
    let _ = connection.call_method(
        Some(WATCHER),
        WATCHER_PATH,
        Some(WATCHER_IFACE),
        "RegisterStatusNotifierHost",
        &(name.as_str()),
    );
}

fn sync_external_watcher(
    connection: &Connection,
    model: &Arc<Mutex<Model>>,
) -> Result<(), Box<dyn Error>> {
    let proxy = Proxy::new(connection, WATCHER, WATCHER_PATH, WATCHER_IFACE)?;
    let services: Vec<String> = proxy.get_property("RegisteredStatusNotifierItems")?;
    let next = external_tray_items(services);
    let mut model = model.lock().unwrap();
    install_external_tray(&mut model, next);
    Ok(())
}

/// Bounded at `MAX_TRAY_ITEMS` so one watcher cannot blow up the tray map.
fn external_tray_items(services: impl IntoIterator<Item = String>) -> BTreeMap<String, TrayItem> {
    let mut next = BTreeMap::new();
    for service in services {
        let (bus, path) = parse_registration(&service, None);
        if bus.is_empty() {
            continue;
        }
        let key = format!("{bus}{path}");
        if next.len() >= MAX_TRAY_ITEMS && !next.contains_key(&key) {
            continue;
        }
        next.insert(
            key,
            TrayItem {
                bus,
                path,
                ..TrayItem::default()
            },
        );
    }
    next
}

fn install_external_tray(model: &mut Model, next: BTreeMap<String, TrayItem>) {
    let same =
        model.tray.len() == next.len() && next.keys().all(|key| model.tray.contains_key(key));
    if !same {
        // Retaining against the bounded set keeps the old map bounded too.
        model.tray.retain(|key, _| next.contains_key(key));
        for (key, item) in next {
            model.tray.entry(key).or_insert(item);
        }
        model.dirty = true;
    }
    // A key that left the watcher must not keep its failure count (and memory)
    // forever; the count only matters while the item is registered.
    let keys = model.tray.keys().cloned().collect::<HashSet<_>>();
    model.tray_failures.retain(|key, _| keys.contains(key));
}

/// Failing items are polled every other cycle: still enough attempts to reach
/// the existing removal threshold, but half the stall from a dead item.
fn should_retry(failures: u8, cycle: u64) -> bool {
    failures == 0 || cycle.is_multiple_of(2)
}

fn refresh_tray(connection: &Connection, model: &Arc<Mutex<Model>>, cycle: u64) {
    let items = {
        let model = model.lock().unwrap();
        model
            .tray
            .iter()
            .filter(|(key, _)| {
                let failures = model.tray_failures.get(*key).copied().unwrap_or(0);
                should_retry(failures, cycle)
            })
            .map(|(key, item)| (key.clone(), item.clone()))
            .collect::<Vec<_>>()
    };
    for (key, item) in items {
        match item_properties(connection, &item) {
            Ok((title, icon, icon_theme_path, status, menu, item_is_menu)) => {
                let mut model = model.lock().unwrap();
                let mut changed = false;
                if let Some(current) = model.tray.get_mut(&key) {
                    if current.title != title
                        || current.icon != icon
                        || current.icon_theme_path != icon_theme_path
                        || current.status != status
                        || current.menu != menu
                        || current.item_is_menu != item_is_menu
                    {
                        current.title = title;
                        current.icon = icon;
                        current.icon_theme_path = icon_theme_path;
                        current.status = status;
                        current.menu = menu;
                        current.item_is_menu = item_is_menu;
                        changed = true;
                    }
                    model.tray_failures.remove(&key);
                }
                if changed {
                    model.dirty = true;
                }
            }
            Err(_) => {
                let removed = {
                    let mut model = model.lock().unwrap();
                    let mut removed = false;
                    if model.tray.contains_key(&key) {
                        let failures = model.tray_failures.entry(key.clone()).or_insert(0);
                        *failures += 1;
                        if *failures > 2 {
                            model.tray_failures.remove(&key);
                            model.tray.remove(&key);
                            if model.tray_menu.as_ref().is_some_and(|menu| menu.id == key) {
                                model.tray_menu = None;
                            }
                            model.dirty = true;
                            removed = model.own_watcher;
                        }
                    }
                    removed
                };
                if removed {
                    let _ = connection.emit_signal(
                        None::<&str>,
                        WATCHER_PATH,
                        WATCHER_IFACE,
                        "StatusNotifierItemUnregistered",
                        &(key.as_str()),
                    );
                }
            }
        }
    }
}

fn item_properties(connection: &Connection, item: &TrayItem) -> Result<ItemInfo, Box<dyn Error>> {
    let proxy = Proxy::new(
        connection,
        item.bus.as_str(),
        item.path.as_str(),
        ITEM_IFACE,
    )?;
    let id = clamp(proxy.get_property::<String>("Id")?, MAX_NAME);
    let title: String = proxy.get_property("Title").unwrap_or_else(|_| id.clone());
    let icon: String = proxy.get_property("IconName").unwrap_or_default();
    let icon = if icon.trim().is_empty() {
        fallback_icon_name(&id)
    } else {
        icon
    };
    let icon_theme_path = proxy
        .get_property::<String>("IconThemePath")
        .ok()
        .filter(|path| {
            path.len() <= 4096 && !path.contains('\0') && std::path::Path::new(path).is_absolute()
        });
    let status: String = proxy
        .get_property("Status")
        .unwrap_or_else(|_| "Passive".to_owned());
    let menu = proxy
        .get_property::<OwnedObjectPath>("Menu")
        .ok()
        .map(|path| path.to_string())
        .filter(|path| path != "/");
    let item_is_menu = proxy.get_property("ItemIsMenu").unwrap_or(false);
    Ok((
        clamp(if title.is_empty() { id } else { title }, MAX_NAME),
        clamp(icon, MAX_NAME),
        icon_theme_path,
        clamp(status, MAX_NAME),
        menu,
        item_is_menu,
    ))
}

fn expire_notifications(model: &Arc<Mutex<Model>>) {
    let now = Instant::now();
    let mut model = model.lock().unwrap();
    let expired = model
        .notifications
        .iter()
        .filter(|(_, notification)| notification.expires.is_some_and(|at| at <= now))
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    for id in expired {
        model.notifications.remove(&id);
        model.signals.push(Signal::Closed(id, 1));
        model.dirty = true;
    }
}

fn flush_signals(connection: &Connection, model: &Arc<Mutex<Model>>) {
    let signals = {
        let mut model = model.lock().unwrap();
        std::mem::take(&mut model.signals)
    };
    for signal in signals {
        let result = match signal {
            Signal::Action(id, action) => connection.emit_signal(
                None::<&str>,
                NOTIFICATIONS_PATH,
                NOTIFICATIONS,
                "ActionInvoked",
                &(id, action),
            ),
            Signal::Closed(id, reason) => connection.emit_signal(
                None::<&str>,
                NOTIFICATIONS_PATH,
                NOTIFICATIONS,
                "NotificationClosed",
                &(id, reason),
            ),
        };
        if let Err(error) = result {
            log::error!(target: "dbus.signal", "signal failed: {error}");
        }
    }
}

fn publish(context: &riced_extension_sdk::Context, model: &Arc<Mutex<Model>>, last: &mut Value) {
    let store = {
        let mut model = model.lock().unwrap();
        if !model.dirty {
            return;
        }
        model.dirty = false;
        snapshot(&model)
    };
    context.publish(store.clone());
    *last = store;
}

fn snapshot(model: &Model) -> Value {
    let tray = model
        .tray
        .iter()
        .map(|(id, item)| {
            json!({
                "id": id,
                "title": clamp(item.title.clone(), MAX_NAME),
                "icon": clamp(item.icon.clone(), MAX_NAME),
                "icon_theme_path": item.icon_theme_path,
                "status": clamp(item.status.clone(), MAX_NAME),
                "menu": item.menu.clone(),
                "item_is_menu": item.item_is_menu,
            })
        })
        .collect::<Vec<_>>();
    let notifications = model
        .notifications
        .values()
        .map(|notification| {
            json!({
                "id": notification.id,
                "app_name": notification.app_name,
                "app_icon": notification.app_icon,
                "summary": notification.summary,
                "body": notification.body,
                "actions": notification.actions.iter().map(|(key, label)| {
                    json!({"key": key, "label": label})
                }).collect::<Vec<_>>(),
                "timeout": notification.timeout,
                "timestamp": notification.created,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "connected": true,
        "capabilities": {
            "tray": model.tray_available,
            "tray_host": model.own_watcher,
            "notifications": model.notifications_available,
        },
        "tray": bounded_array(tray, MAX_LINE / 4),
        // Menu entries are bounded too: one oversized item would make the whole
        // State message exceed the wire limit and drop tray and notifications.
        "tray_menu": model.tray_menu.as_ref().map(|menu| {
            let items = menu.items.as_array().cloned().unwrap_or_default();
            let total = items.len();
            let items = bounded_array(items, MAX_LINE / 4);
            let error = if items.len() < total {
                Some("menu too large; entries omitted".to_owned())
            } else {
                menu.error.clone()
            };
            json!({
                "id": menu.id,
                "revision": menu.revision,
                "items": items,
                "error": error,
            })
        }),
        "notifications": bounded_array(notifications, MAX_LINE / 4),
    })
}

fn empty(connected: bool) -> Value {
    json!({
        "connected": connected,
        "capabilities": {
            "tray": false,
            "tray_host": false,
            "notifications": false,
        },
        "tray": [],
        "tray_menu": Value::Null,
        "notifications": [],
    })
}

fn parse_registration(service: &str, sender: Option<&str>) -> (String, String) {
    if service.starts_with('/') {
        return (sender.unwrap_or_default().to_owned(), service.to_owned());
    }
    if let Some((bus, path)) = service.split_once('/')
        && !bus.is_empty()
        && !path.is_empty()
    {
        let path = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        return (bus.to_owned(), path);
    }
    (service.to_owned(), "/StatusNotifierItem".to_owned())
}

/// Stores a tray registration unless the cap is reached. Re-registering an
/// existing key always succeeds.
fn add_tray_item(model: &mut Model, key: String, item: TrayItem) -> bool {
    if !model.tray.contains_key(&key) && model.tray.len() >= MAX_TRAY_ITEMS {
        return false;
    }
    model.tray.insert(key, item);
    model.dirty = true;
    true
}

struct Watcher {
    model: Arc<Mutex<Model>>,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    async fn register_status_notifier_item(
        &self,
        service: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = header.sender().map(|sender| sender.to_string());
        let (bus, path) = parse_registration(&service, sender.as_deref());
        if bus.is_empty() || !path.starts_with('/') {
            return Err(zbus::fdo::Error::InvalidArgs("invalid tray item".into()));
        }
        let key = format!("{bus}{path}");
        {
            let mut model = self.model.lock().unwrap();
            if !add_tray_item(
                &mut model,
                key.clone(),
                TrayItem {
                    bus,
                    path,
                    ..TrayItem::default()
                },
            ) {
                // Refuse before the registered signal so clients never believe
                // in an item the host did not store.
                return Err(zbus::fdo::Error::LimitsExceeded(
                    "too many tray items".into(),
                ));
            }
        }
        Self::status_notifier_item_registered(&emitter, &key).await?;
        Ok(())
    }

    async fn register_status_notifier_host(
        &self,
        _service: String,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        Self::status_notifier_host_registered(&emitter).await?;
        Ok(())
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.model.lock().unwrap().tray.keys().cloned().collect()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }
}

struct NotificationsServer {
    model: Arc<Mutex<Model>>,
}

#[interface(name = "org.freedesktop.Notifications")]
impl NotificationsServer {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        _hints: HashMap<String, zbus::zvariant::OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let mut model = self.model.lock().unwrap();
        let id = if replaces_id != 0 && model.notifications.contains_key(&replaces_id) {
            replaces_id
        } else {
            loop {
                model.next_notification = model.next_notification.wrapping_add(1).max(1);
                if !model.notifications.contains_key(&model.next_notification) {
                    break;
                }
            }
            model.next_notification
        };
        let timeout = match expire_timeout {
            -1 => 5_000,
            value if value > 0 => value as u32,
            _ => 0,
        };
        let actions: Vec<(String, String)> = actions
            .chunks_exact(2)
            .take(MAX_ACTIONS)
            .map(|pair| {
                (
                    clamp(pair[0].clone(), MAX_NAME),
                    clamp(pair[1].clone(), MAX_NAME),
                )
            })
            .collect();
        if model.notifications.len() >= MAX_NOTIFICATIONS
            && !model.notifications.contains_key(&id)
            && let Some(oldest) = model
                .notifications
                .values()
                .min_by_key(|notification| notification.created)
                .map(|notification| notification.id)
        {
            model.notifications.remove(&oldest);
            model.signals.push(Signal::Closed(oldest, 4));
        }
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        model.notifications.insert(
            id,
            Notification {
                id,
                app_name: clamp(app_name, MAX_NAME),
                app_icon: clamp(app_icon, MAX_NAME),
                summary: clamp(summary, MAX_TEXT),
                body: clamp(body, MAX_TEXT),
                actions,
                timeout,
                created,
                expires: (timeout > 0)
                    .then(|| Instant::now() + Duration::from_millis(timeout as u64)),
            },
        );
        model.dirty = true;
        id
    }

    fn close_notification(&self, id: u32) {
        let mut model = self.model.lock().unwrap();
        if model.notifications.remove(&id).is_some() {
            model.signals.push(Signal::Closed(id, 3));
            model.dirty = true;
        }
    }

    fn get_capabilities(&self) -> Vec<String> {
        vec![
            "body".into(),
            "actions".into(),
            "icon-static".into(),
            "persistence".into(),
        ]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "riced".into(),
            "riced".into(),
            env!("CARGO_PKG_VERSION").into(),
            "1.2".into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_when_another_owner_replaced_us() {
        assert!(is_owner(Some(":1.42"), ":1.42"));
        assert!(!is_owner(Some(":1.42"), ":1.7"));
        assert!(!is_owner(None, ":1.7"));
    }

    #[test]
    fn parses_item_registrations() {
        assert_eq!(
            parse_registration("org.example.Item", None),
            (
                "org.example.Item".to_owned(),
                "/StatusNotifierItem".to_owned()
            )
        );
        assert_eq!(
            parse_registration(":1.42/StatusNotifierItem", None),
            (":1.42".to_owned(), "/StatusNotifierItem".to_owned())
        );
        assert_eq!(
            parse_registration("/Custom/Path", Some(":1.7")),
            (":1.7".to_owned(), "/Custom/Path".to_owned())
        );
    }

    #[test]
    fn icon_fallback_strips_status_icon_suffix() {
        assert_eq!(fallback_icon_name("vesktop_status_icon_1"), "vesktop");
        assert_eq!(fallback_icon_name("TelegramDesktop"), "telegramdesktop");
        assert_eq!(fallback_icon_name("steam"), "steam");
        assert_eq!(fallback_icon_name("_status_icon_1"), "_status_icon_1");
    }

    #[test]
    fn empty_store_is_valid() {
        let store = empty(false);
        assert_eq!(store["connected"], false);
        assert_eq!(store["tray"], json!([]));
        assert_eq!(store["tray_menu"], Value::Null);
    }

    #[test]
    fn tray_registrations_are_capped() {
        let mut model = Model::default();
        for index in 0..MAX_TRAY_ITEMS {
            assert!(add_tray_item(
                &mut model,
                format!(":1.{index}/StatusNotifierItem"),
                TrayItem::default()
            ));
        }
        assert!(!add_tray_item(
            &mut model,
            ":1.extra/StatusNotifierItem".into(),
            TrayItem::default()
        ));
        assert_eq!(model.tray.len(), MAX_TRAY_ITEMS);
        // Re-registering a known item keeps working at the cap.
        assert!(add_tray_item(
            &mut model,
            ":1.0/StatusNotifierItem".into(),
            TrayItem::default()
        ));
    }

    #[test]
    fn external_tray_sync_is_capped() {
        let services = (0..MAX_TRAY_ITEMS * 2)
            .map(|index| format!(":1.{index}/StatusNotifierItem"))
            .collect::<Vec<_>>();
        let next = external_tray_items(services);
        assert_eq!(next.len(), MAX_TRAY_ITEMS);

        // An old map larger than the cap is replaced, not merged past it.
        let mut model = Model::default();
        for index in 0..MAX_TRAY_ITEMS + 10 {
            model
                .tray
                .insert(format!("old{index}"), TrayItem::default());
        }
        install_external_tray(&mut model, next);
        assert_eq!(model.tray.len(), MAX_TRAY_ITEMS);
        assert!(!model.tray.contains_key("old0"));
    }

    fn menu(id: &str) -> TrayMenu {
        TrayMenu {
            id: id.to_owned(),
            revision: 1,
            items: Value::Array(Vec::new()),
            ids: HashSet::new(),
            error: None,
        }
    }

    #[test]
    fn stale_menu_fetches_do_not_install() {
        let mut model = Model {
            tray_menu: Some(menu("item-a")),
            ..Model::default()
        };
        // Two overlapping opens: the older generation loses.
        let older = model.tray_menu_generation;
        model.tray_menu_generation += 1;
        let newer = model.tray_menu_generation;
        assert!(!menu_is_current(&model, older, None));
        assert!(menu_is_current(&model, newer, None));

        // A close during a fetch bumps the generation and clears the menu.
        model.tray_menu_generation += 1;
        model.tray_menu = None;
        assert!(!menu_is_current(&model, newer, None));

        // A different menu opening makes the old id stale.
        model.tray_menu = Some(menu("item-b"));
        let generation = model.tray_menu_generation;
        assert!(!menu_is_current(&model, generation, Some("item-a")));
        assert!(menu_is_current(&model, generation, Some("item-b")));
    }

    #[test]
    fn failing_tray_items_are_retried_every_other_cycle() {
        assert!(should_retry(0, 0));
        assert!(should_retry(0, 1));
        assert!(should_retry(1, 0));
        assert!(!should_retry(1, 1));
        assert!(!should_retry(2, 7));
        // Still attempted often enough to reach the removal threshold.
        assert!(should_retry(2, 8));
    }

    #[test]
    fn file_uris_decode_to_local_paths() {
        assert_eq!(
            file_uri_path("file:///home/user/My%20File.txt").unwrap(),
            "/home/user/My File.txt"
        );
        assert_eq!(
            file_uri_path("file://localhost/tmp/a%2Bb").unwrap(),
            "/tmp/a+b"
        );
        for uri in [
            "file:///bad%2",
            "file:///bad%zz",
            "https://example.com/x",
            "file://",
            "file://otherhost/tmp/x",
            "file:///tmp/nul%00.txt",
        ] {
            assert!(file_uri_path(uri).is_err(), "{uri}");
        }
    }

    #[test]
    fn large_notification_snapshots_fit_the_wire_limit() {
        let model = Arc::new(Mutex::new(Model::default()));
        let server = NotificationsServer {
            model: Arc::clone(&model),
        };
        for _ in 0..MAX_NOTIFICATIONS + 1 {
            server.notify(
                "app".into(),
                0,
                "icon".into(),
                "\0".repeat(MAX_TEXT),
                "🦀".repeat(MAX_TEXT),
                vec!["action".into(), "\0".repeat(MAX_NAME)],
                HashMap::new(),
                0,
            );
        }
        let model = model.lock().unwrap();
        assert_eq!(model.notifications.len(), MAX_NOTIFICATIONS);
        let store = snapshot(&model);
        assert!(!store["notifications"].as_array().unwrap().is_empty());
        let message = riced_extension_sdk::ToHost::State { store };
        assert!(serde_json::to_vec(&message).unwrap().len() < MAX_LINE);
    }

    #[test]
    fn notification_actions_and_close_reasons_are_validated() {
        let model = Arc::new(Mutex::new(Model::default()));
        let server = NotificationsServer {
            model: Arc::clone(&model),
        };
        let id = server.notify(
            "app".into(),
            0,
            "".into(),
            "summary".into(),
            "body".into(),
            vec!["open".into(), "Open".into()],
            HashMap::new(),
            0,
        );
        assert!(invoke_notification_action(&model, id, "unknown").is_err());
        expire_notifications(&model);
        assert!(model.lock().unwrap().notifications.contains_key(&id));
        server.close_notification(id);
        assert!(
            matches!(model.lock().unwrap().signals.as_slice(), [Signal::Closed(closed, 3)] if *closed == id)
        );
    }

    #[test]
    fn notifications_replace_expire_and_close() {
        let model = Arc::new(Mutex::new(Model::default()));
        let server = NotificationsServer {
            model: Arc::clone(&model),
        };
        let hints = HashMap::new();

        let id = server.notify(
            "app".into(),
            0,
            "icon".into(),
            "summary".into(),
            "body".into(),
            Vec::new(),
            hints.clone(),
            0,
        );
        assert_eq!(id, 1);
        let replacement = server.notify(
            "app".into(),
            id,
            "icon".into(),
            "new".into(),
            "body".into(),
            Vec::new(),
            hints.clone(),
            0,
        );
        assert_eq!(replacement, id);
        assert_eq!(model.lock().unwrap().notifications.len(), 1);

        model
            .lock()
            .unwrap()
            .notifications
            .get_mut(&id)
            .unwrap()
            .expires = Some(Instant::now() - Duration::from_millis(1));
        expire_notifications(&model);
        assert!(model.lock().unwrap().notifications.is_empty());
        assert!(matches!(
            model.lock().unwrap().signals.as_slice(),
            [Signal::Closed(closed, 1)] if *closed == id
        ));

        model.lock().unwrap().signals.clear();
        let second = server.notify(
            "app".into(),
            0,
            "icon".into(),
            "summary".into(),
            "body".into(),
            vec!["default".into(), "Open".into()],
            hints,
            0,
        );
        invoke_notification_action(&model, second, "default").unwrap();
        assert!(matches!(
            model.lock().unwrap().signals.as_slice(),
            [Signal::Action(action_id, action), Signal::Closed(closed, 2)]
                if *action_id == second && action == "default" && *closed == second
        ));
    }

    #[test]
    fn notification_options_are_validated_and_defaulted() {
        let parsed = notice(&json!({ "summary": "shot" })).unwrap();
        assert_eq!(parsed.app_name, "riced");
        assert_eq!(parsed.icon, "");
        assert_eq!(parsed.body, "");
        assert_eq!(parsed.timeout, 5_000);
        assert_eq!(parsed.urgency, 1);

        let parsed = notice(&json!({
            "summary": "long",
            "body": "b",
            "app_name": "wallpaper",
            "icon": "preferences-desktop-wallpaper",
            "timeout": 0,
            "urgency": "critical",
        }))
        .unwrap();
        assert_eq!(parsed.body, "b");
        assert_eq!(parsed.timeout, 0);
        assert_eq!(parsed.urgency, 2);

        let clamped = notice(&json!({ "summary": "x".repeat(MAX_TEXT + 10) })).unwrap();
        assert_eq!(clamped.summary.chars().count(), MAX_TEXT);

        for invalid in [
            json!({}),
            json!({ "summary": "" }),
            json!({ "summary": 1 }),
            json!({ "summary": "a", "body": 1 }),
            json!({ "summary": "a", "timeout": -1 }),
            json!({ "summary": "a", "timeout": 1.5 }),
            json!({ "summary": "a", "timeout": 60_001 }),
            json!({ "summary": "a", "urgency": "urgent" }),
            json!({ "summary": "a", "urgency": 2 }),
            json!({ "summary": "a", "urgency": "critical", "category": "x" }),
            json!("not a table"),
        ] {
            assert!(notice(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn hidden_entries_do_not_use_up_the_menu_budget() {
        let children = (0..MAX_MENU_ITEMS + 10)
            .map(|id| layout(id as i32, &[("visible", flag(false))], vec![]))
            .chain([
                layout(500, &[("label", text("One"))], vec![]),
                layout(501, &[("label", text("Two"))], vec![]),
            ])
            .collect();
        let root = layout(0, &[], children);
        let mut count = 0;
        let mut ids = HashSet::new();
        let root = parse_layout(root, 0, &mut count, &mut ids).unwrap();
        let items = root["children"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["label"], "One");
    }

    #[test]
    fn oversized_menu_snapshots_fit_the_wire_limit() {
        let mut model = Model::default();
        let items = (0..500)
            .map(|id| json!({"id": id, "label": "x".repeat(1000)}))
            .collect::<Vec<_>>();
        model.tray_menu = Some(TrayMenu {
            id: "menu".into(),
            revision: 1,
            items: Value::Array(items),
            ids: HashSet::new(),
            error: None,
        });
        let store = snapshot(&model);
        assert!(
            store["tray_menu"]["items"].as_array().unwrap().len() < 500,
            "menu entries must be bounded"
        );
        assert_eq!(
            store["tray_menu"]["error"],
            "menu too large; entries omitted"
        );
        let message = riced_extension_sdk::ToHost::State { store };
        assert!(serde_json::to_vec(&message).unwrap().len() < MAX_LINE);
    }

    #[test]
    fn menu_type_and_toggle_are_bounded() {
        let long = "x".repeat(MAX_MENU_TEXT + 20);
        let child = layout(
            1,
            &[("type", text(&long)), ("toggle-type", text(&long))],
            vec![],
        );
        let root = layout(0, &[], vec![child]);
        let mut count = 0;
        let mut ids = HashSet::new();
        let root = parse_layout(root, 0, &mut count, &mut ids).unwrap();
        let item = &root["children"][0];
        assert_eq!(
            item["type"].as_str().unwrap().chars().count(),
            MAX_MENU_TEXT
        );
        assert_eq!(
            item["toggle"].as_str().unwrap().chars().count(),
            MAX_MENU_TEXT
        );
    }

    fn text(value: &str) -> OwnedValue {
        VariantValue::from(value).try_into().unwrap()
    }

    fn flag(value: bool) -> OwnedValue {
        VariantValue::from(value).try_into().unwrap()
    }

    fn number(value: i32) -> OwnedValue {
        VariantValue::from(value).try_into().unwrap()
    }

    fn layout(id: i32, properties: &[(&str, OwnedValue)], children: Vec<RawLayout>) -> RawLayout {
        let properties = properties
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        let children = children
            .into_iter()
            .map(|child| {
                let value: VariantValue<'static> = child.into();
                OwnedValue::try_from(value).unwrap()
            })
            .collect();
        (id, properties, children)
    }

    #[test]
    fn parses_nested_menu_items_and_skips_hidden_entries() {
        let child = layout(
            7,
            &[("label", text("Open")), ("icon-name", text("firefox"))],
            vec![],
        );
        let separator = layout(8, &[("type", text("separator"))], vec![]);
        let hidden = layout(
            9,
            &[("label", text("Hidden")), ("visible", flag(false))],
            vec![],
        );
        let toggle = layout(
            10,
            &[
                ("label", text("Enabled")),
                ("toggle-type", text("checkmark")),
                ("toggle-state", number(1)),
            ],
            vec![],
        );
        let root = layout(0, &[], vec![child, separator, hidden, toggle]);
        let mut count = 0;
        let mut ids = HashSet::new();
        let root = parse_layout(root, 0, &mut count, &mut ids).unwrap();
        let items = root["children"].as_array().unwrap();

        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["label"], "Open");
        assert_eq!(items[0]["icon"], "firefox");
        assert_eq!(items[1]["type"], "separator");
        assert_eq!(items[2]["checked"], true);
        assert_eq!(items[2]["toggle"], "checkmark");
        assert!(!ids.contains(&9));
    }

    #[test]
    fn menu_parser_bounds_depth_siblings_and_text() {
        let mut child = layout(1, &[("label", text("leaf"))], vec![]);
        for id in 2..=MAX_MENU_DEPTH + 2 {
            child = layout(id as i32, &[], vec![child]);
        }
        let mut count = 0;
        let mut ids = HashSet::new();
        let items = parse_layout(child, 0, &mut count, &mut ids);
        assert!(items.is_some());
        assert!(count <= MAX_MENU_DEPTH + 1);

        let children = (1..=MAX_MENU_ITEMS + 10)
            .map(|id| {
                layout(
                    id as i32,
                    &[("label", text(&"x".repeat(MAX_MENU_TEXT + 20)))],
                    vec![],
                )
            })
            .collect();
        let root = layout(0, &[], children);
        let mut count = 0;
        let mut ids = HashSet::new();
        let root = parse_layout(root, 0, &mut count, &mut ids).unwrap();
        let items = root["children"].as_array().unwrap();
        assert_eq!(items.len(), MAX_MENU_ITEMS - 1);
        assert_eq!(
            items[0]["label"].as_str().unwrap().chars().count(),
            MAX_MENU_TEXT
        );
    }
}
