//! The a11y bus (Linux): its address from `org.a11y.Bus.GetAddress` on the
//! session bus, the `org.a11y.Status.IsEnabled` switch, connection pids, and
//! uncached proxies for one object.

use atspi::proxy::accessible::AccessibleProxyBlocking;
use atspi::proxy::action::ActionProxyBlocking;
use atspi::proxy::bus::{BusProxyBlocking, StatusProxyBlocking};
use atspi::proxy::component::ComponentProxyBlocking;
use atspi::proxy::editable_text::EditableTextProxyBlocking;
use atspi::proxy::text::TextProxyBlocking;
use zbus::blocking::Connection;
use zbus::proxy::CacheProperties;

/// Registry bus name and the root object every registry and app exposes.
pub const REGISTRY: &str = "org.a11y.atspi.Registry";
pub const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";

fn err(what: &str) -> impl Fn(zbus::Error) -> String + '_ {
    move |e| format!("at-spi: {what}: {e}")
}

/// Whether toolkit accessibility is on (`org.a11y.Status.IsEnabled`).
pub fn is_enabled(session: &Connection) -> Result<bool, String> {
    StatusProxyBlocking::new(session).map_err(err("status proxy"))?.is_enabled().map_err(err("IsEnabled"))
}

/// Turn toolkit accessibility on for this session (`--enable-a11y`). Apps
/// started earlier must restart to expose a tree; Qt apps also honour
/// `QT_LINUX_ACCESSIBILITY_ALWAYS_ON=1`.
pub fn enable_a11y() -> Result<(), String> {
    let session = Connection::session().map_err(err("session bus"))?;
    StatusProxyBlocking::new(&session)
        .map_err(err("status proxy"))?
        .set_is_enabled(true)
        .map_err(err("set IsEnabled"))
}

/// Connect to the a11y bus. Refuses when accessibility is off.
pub fn open() -> Result<Connection, String> {
    let session = Connection::session().map_err(err("session bus"))?;
    if !is_enabled(&session)? {
        return Err("at-spi: accessibility is off (org.a11y.Status.IsEnabled = false); \
                    start with --enable-a11y and restart the target app"
            .into());
    }
    let address = BusProxyBlocking::new(&session).map_err(err("bus proxy"))?.get_address().map_err(err("GetAddress"))?;
    zbus::blocking::connection::Builder::address(address.as_str())
        .map_err(err("a11y bus address"))?
        .build()
        .map_err(err("a11y bus connect"))
}

/// The pid behind a bus name on the a11y bus.
pub fn pid_of(conn: &Connection, name: &str) -> Option<u32> {
    let dbus = zbus::blocking::fdo::DBusProxy::new(conn).ok()?;
    let name = zbus::names::BusName::try_from(name).ok()?;
    dbus.get_connection_unix_process_id(name).ok()
}

/// One object: bus name plus path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Obj {
    pub name: String,
    pub path: String,
}

impl Obj {
    pub fn from_ref(r: &atspi::ObjectRefOwned) -> Option<Obj> {
        if r.is_null() {
            return None;
        }
        Some(Obj { name: r.name_as_str()?.to_string(), path: r.path_as_str().to_string() })
    }
}

macro_rules! uncached {
    ($fn:ident, $ty:ident) => {
        pub fn $fn<'a>(conn: &'a Connection, o: &Obj) -> Result<$ty<'a>, String> {
            $ty::builder(conn)
                .destination(o.name.clone())
                .and_then(|b| b.path(o.path.clone()))
                .and_then(|b| b.cache_properties(CacheProperties::No).build())
                .map_err(err(stringify!($ty)))
        }
    };
}

uncached!(accessible, AccessibleProxyBlocking);
uncached!(action, ActionProxyBlocking);
uncached!(component, ComponentProxyBlocking);
uncached!(editable_text, EditableTextProxyBlocking);
uncached!(text, TextProxyBlocking);
