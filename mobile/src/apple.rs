use std::{
    collections::HashSet,
    ffi::{CStr, c_char},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use super::{
    Client, Embedded, INSTANCE, INVALID_ARGUMENTS, Instance, acquire, current_port, guarded, start,
    stop,
};

/// # Safety
/// A non-null directory must point to a readable, NUL-terminated UTF-8 string
/// for the duration of this call. No pointer is retained by the server.
#[unsafe(export_name = "CrabServerStart")]
pub unsafe extern "C" fn start_server(port: i32, directory: *const c_char) -> i32 {
    guarded(|| {
        if directory.is_null() {
            return Err(INVALID_ARGUMENTS);
        }
        // SAFETY: The caller guarantees a readable C string and we checked null.
        let path = unsafe { CStr::from_ptr(directory) }
            .to_str()
            .map_err(|_| INVALID_ARGUMENTS)?;
        start(port, path, None)
    })
}

/// Start with access for one exact HTTP(S) web player origin.
///
/// # Safety
/// Both pointers must be null or point to readable, NUL-terminated UTF-8
/// strings for this call. Null pointers are rejected, no pointers are retained.
#[unsafe(export_name = "CrabServerStartForPlayer")]
pub unsafe extern "C" fn start_for_player(
    port: i32,
    directory: *const c_char,
    origin: *const c_char,
) -> i32 {
    guarded(|| {
        if directory.is_null() || origin.is_null() {
            return Err(INVALID_ARGUMENTS);
        }
        // SAFETY: Both strings are valid for the duration of this call.
        let (directory, origin) = unsafe { (CStr::from_ptr(directory), CStr::from_ptr(origin)) };
        let path = directory.to_str().map_err(|_| INVALID_ARGUMENTS)?;
        let origin = origin.to_str().map_err(|_| INVALID_ARGUMENTS)?;
        start(port, path, Some(origin))
    })
}

#[unsafe(export_name = "CrabServerStop")]
pub extern "C" fn stop_server() -> i32 {
    guarded(stop)
}

#[unsafe(export_name = "CrabServerPort")]
pub extern "C" fn server_port() -> i32 {
    guarded(current_port)
}

#[unsafe(export_name = "CrabServerIsRunning")]
pub extern "C" fn is_running() -> bool {
    server_port() > 0
}

// The application can keep several references and may deliver an old TSStop
// after a background/foreground transition. Never reuse a previous generation.
pub(super) struct Clients {
    directory: PathBuf,
    limits: Embedded,
    handles: HashSet<u64>,
}

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

fn open_client(directory: PathBuf, port: u16, limits: Embedded) -> Option<u64> {
    let mut slot = acquire().ok()?;
    if slot.is_none() {
        let mut instance = Instance::launch(port, &directory, limits, Client::TsBridge).ok()?;
        instance.bridge = Some(Clients {
            directory: directory.clone(),
            limits,
            handles: HashSet::new(),
        });
        *slot = Some(instance);
    }
    let instance = slot.as_mut()?;
    let clients = instance.bridge.as_mut()?;
    if instance.port != port || clients.directory != directory || clients.limits != limits {
        return None;
    }
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    (handle != 0 && clients.handles.insert(handle)).then_some(handle)
}

/// Starts a TSBridge session. Returns zero on failure.
///
/// # Safety
/// A non-null cache_dir must remain a valid NUL-terminated UTF-8 C string
/// for the call. The pointer is neither modified nor retained.
#[unsafe(export_name = "TSStart")]
pub unsafe extern "C" fn ts_start(
    cache_dir: *mut c_char,
    port: i32,
    max_disk_mb: i32,
    no_upload: i32,
) -> u64 {
    std::panic::catch_unwind(|| {
        let directory = if cache_dir.is_null() {
            ""
        } else {
            // SAFETY: TSBridge guarantees a readable C string for this call.
            unsafe { CStr::from_ptr(cache_dir) }.to_str().ok()?
        };
        let path = if directory.is_empty() {
            std::env::temp_dir().join("crabserver")
        } else {
            PathBuf::from(directory)
        };
        let port = if port <= 0 {
            8090
        } else {
            u16::try_from(port).ok()?
        };
        let limits = Embedded {
            no_upload: no_upload != 0,
            max_disk_mib: u32::try_from(max_disk_mb).ok().filter(|value| *value > 0),
        };
        open_client(path, port, limits)
    })
    .ok()
    .flatten()
    .unwrap_or(0)
}

#[unsafe(export_name = "TSGetPort")]
pub extern "C" fn ts_get_port(handle: u64) -> i32 {
    std::panic::catch_unwind(|| {
        let slot = INSTANCE.lock().ok()?;
        let instance = slot.as_ref()?;
        let clients = instance.bridge.as_ref()?;
        (clients.handles.contains(&handle) && instance.server.is_running())
            .then_some(i32::from(instance.port))
    })
    .ok()
    .flatten()
    .unwrap_or(-1)
}

#[unsafe(export_name = "TSStop")]
pub extern "C" fn ts_stop(handle: u64) {
    let _ = std::panic::catch_unwind(|| {
        let Ok(mut slot) = INSTANCE.lock() else {
            return;
        };
        let Some(clients) = slot.as_mut().and_then(|instance| instance.bridge.as_mut()) else {
            return;
        };
        if clients.handles.remove(&handle)
            && clients.handles.is_empty()
            && let Some(instance) = slot.take()
        {
            let _ = instance.stop();
        }
    });
}
