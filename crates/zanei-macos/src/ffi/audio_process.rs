//! CoreAudio process objects: which processes run audio input, and change listeners.
//!
//! Only HAL properties are read. No device is opened, no audio is captured, and no
//! permission is requested: macOS answers these reads without microphone access.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, c_char, c_void},
    mem::{size_of, size_of_val, transmute},
    path::PathBuf,
    ptr, slice,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::SyncSender,
    },
};

use super::app_directory::cf_string;

type AudioObjectId = u32;
type OsStatus = i32;
type ListenerProc =
    unsafe extern "C" fn(AudioObjectId, u32, *const PropertyAddress, *mut c_void) -> OsStatus;
type Registration = unsafe extern "C" fn(
    AudioObjectId,
    *const PropertyAddress,
    ListenerProc,
    *mut c_void,
) -> OsStatus;

const SYSTEM_OBJECT: AudioObjectId = 1;
const SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const ELEMENT_MAIN: u32 = 0;
const PROCESS_OBJECT_LIST: u32 = u32::from_be_bytes(*b"prs#");
const PROCESS_PID: u32 = u32::from_be_bytes(*b"ppid");
const PROCESS_BUNDLE_ID: u32 = u32::from_be_bytes(*b"pbid");
const PROCESS_IS_RUNNING_INPUT: u32 = u32::from_be_bytes(*b"piri");
const SERVICE_RESTARTED: u32 = u32::from_be_bytes(*b"srst");
const NO_ERROR: OsStatus = 0;
const PATH_BUFFER_BYTES: usize = 4 * 1024;
const RTLD_DEFAULT: *mut c_void = -2_isize as *mut c_void;
const PROC_PIDT_SHORTBSDINFO: i32 = 13;

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

const fn address(selector: u32) -> PropertyAddress {
    PropertyAddress {
        selector,
        scope: SCOPE_GLOBAL,
        element: ELEMENT_MAIN,
    }
}

/// One process the HAL reports as running audio input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct NativeInputProcess {
    pub(crate) pid: i32,
    pub(crate) bundle_id: Option<String>,
}

/// Whether this macOS exposes per-process audio objects (macOS 14 or later).
pub(crate) fn process_objects_supported() -> bool {
    // SAFETY: the address is a valid, initialized property address on the system object.
    unsafe { AudioObjectHasProperty(SYSTEM_OBJECT, &address(PROCESS_OBJECT_LIST)) != 0 }
}

/// The processes running audio input, or `None` when the HAL did not answer.
pub(crate) fn input_processes() -> Option<Vec<NativeInputProcess>> {
    let processes = process_objects()?
        .into_iter()
        .filter(|object| read_u32(*object, PROCESS_IS_RUNNING_INPUT) == Some(1))
        .filter_map(|object| {
            let pid = i32::try_from(read_u32(object, PROCESS_PID)?).ok()?;
            Some(NativeInputProcess {
                pid,
                bundle_id: read_string(object, PROCESS_BUNDLE_ID),
            })
        })
        .collect();
    Some(processes)
}

fn process_objects() -> Option<Vec<AudioObjectId>> {
    let mut size = 0_u32;
    // SAFETY: valid object, address, and out pointer; no qualifier.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            SYSTEM_OBJECT,
            &address(PROCESS_OBJECT_LIST),
            0,
            ptr::null(),
            &mut size,
        )
    };
    if status != NO_ERROR {
        return None;
    }
    let mut objects = vec![0; size as usize / size_of::<AudioObjectId>()];
    // The list can shrink between the two reads; keep what the HAL wrote.
    let written = read(SYSTEM_OBJECT, PROCESS_OBJECT_LIST, &mut objects[..])?;
    objects.truncate(written / size_of::<AudioObjectId>());
    Some(objects)
}

/// Reads a property into `value`, returning the bytes the HAL wrote.
fn read<T: ?Sized>(object: AudioObjectId, selector: u32, value: &mut T) -> Option<usize> {
    let mut size = size_of_val(value) as u32;
    // SAFETY: `value` is writable for `size` bytes, the shape each selector returns.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &address(selector),
            0,
            ptr::null(),
            &mut size,
            (&raw mut *value).cast(),
        )
    };
    (status == NO_ERROR).then_some(size as usize)
}

fn read_u32(object: AudioObjectId, selector: u32) -> Option<u32> {
    let mut value = 0_u32;
    (read(object, selector, &mut value)? == size_of::<u32>()).then_some(value)
}

fn read_string(object: AudioObjectId, selector: u32) -> Option<String> {
    let mut value: *const c_void = ptr::null();
    if read(object, selector, &mut value)? != size_of::<*const c_void>() || value.is_null() {
        return None;
    }
    // The property is a retained CFStringRef, released here.
    let text = cf_string(value).ok();
    // SAFETY: balances the retained reference the HAL returned.
    unsafe { CFRelease(value) };
    text.filter(|text| !text.is_empty())
}

pub(crate) fn executable_path(pid: i32) -> Option<PathBuf> {
    let mut buffer = vec![0_u8; PATH_BUFFER_BYTES];
    // SAFETY: the buffer is writable for its full length.
    let length = unsafe { proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
    buffer.truncate(length);
    String::from_utf8(buffer).ok().map(PathBuf::from)
}

/// `struct proc_bsdshortinfo` from `<sys/proc_info.h>`, 64 bytes; only the parent is read.
#[repr(C)]
#[derive(Default)]
struct ShortBsdInfo {
    pid: u32,
    parent_pid: u32,
    rest: [u32; 14],
}

/// The parent of `pid`, such as the recorder for the transcription helper it started.
pub(crate) fn parent_pid(pid: i32) -> Option<i32> {
    let mut info = ShortBsdInfo::default();
    let size = size_of::<ShortBsdInfo>() as i32;
    // SAFETY: `info` is writable for `size` bytes, the shape this flavor writes.
    let written =
        unsafe { proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, (&raw mut info).cast(), size) };
    if written != size {
        return None;
    }
    i32::try_from(info.parent_pid).ok()
}

/// The process macOS holds responsible for `pid`, such as a browser for its audio helper.
///
/// `responsibility_get_pid_responsible_for_pid` is not public API. It is looked up at run
/// time so that a macOS without it still launches; callers then attribute by path alone,
/// which misses only helpers that live outside their app (WebKit's GPU process).
pub(crate) fn responsible_pid(pid: i32) -> Option<i32> {
    type Responsible = unsafe extern "C" fn(i32) -> i32;
    static SYMBOL: OnceLock<Option<usize>> = OnceLock::new();
    let symbol = (*SYMBOL.get_or_init(|| {
        const NAME: &CStr = c"responsibility_get_pid_responsible_for_pid";
        // SAFETY: dlsym with RTLD_DEFAULT and a NUL-terminated name only looks the symbol up.
        let address = unsafe { dlsym(RTLD_DEFAULT, NAME.as_ptr()) };
        (!address.is_null()).then_some(address as usize)
    }))?;
    // SAFETY: the symbol has had this C signature since macOS 10.14.
    let function: Responsible = unsafe { transmute::<usize, Responsible>(symbol) };
    let responsible = unsafe { function(pid) };
    (responsible > 0).then_some(responsible)
}

/// Change listeners on the process list, on each process's input state, and on a
/// restart of the audio service, which drops every registration.
///
/// The HAL calls back on its own thread with a registration id, never a pointer, so a
/// callback racing with removal finds no wake-up instead of freed memory.
pub(crate) struct ProcessListeners {
    id: usize,
    system: Vec<u32>,
    watched: BTreeSet<AudioObjectId>,
}

/// Where a callback reports: a wake-up, and whether the audio service restarted.
pub(crate) struct Wakeup {
    pub(crate) changes: SyncSender<()>,
    pub(crate) restarted: Arc<AtomicBool>,
}

static NEXT_LISTENER_ID: AtomicUsize = AtomicUsize::new(1);
static WAKEUPS: Mutex<BTreeMap<usize, Wakeup>> = Mutex::new(BTreeMap::new());

impl ProcessListeners {
    /// Registers the listeners. Fails when the HAL rejects one on the system object;
    /// a process listener that fails is retried by the next `watch_new_processes`.
    pub(crate) fn new(wakeup: Wakeup) -> Result<Self, String> {
        let id = NEXT_LISTENER_ID.fetch_add(1, Ordering::Relaxed);
        lock_wakeups().insert(id, wakeup);
        let mut listeners = Self {
            id,
            system: Vec::new(),
            watched: BTreeSet::new(),
        };
        for selector in [PROCESS_OBJECT_LIST, SERVICE_RESTARTED] {
            let status =
                listeners.register(AudioObjectAddPropertyListener, SYSTEM_OBJECT, selector);
            if status != NO_ERROR {
                return Err(format!(
                    "CoreAudio rejected a change listener (status {status})"
                ));
            }
            listeners.system.push(selector);
        }
        listeners.watch_new_processes();
        Ok(listeners)
    }

    /// Adds input listeners for processes that appeared since the last call and forgets
    /// the objects of processes that are gone, whose listeners went with them.
    pub(crate) fn watch_new_processes(&mut self) {
        let Some(current) = process_objects() else {
            return;
        };
        let add = AudioObjectAddPropertyListener;
        let watched = current
            .into_iter()
            .filter(|object| {
                self.watched.contains(object)
                    || self.register(add, *object, PROCESS_IS_RUNNING_INPUT) == NO_ERROR
            })
            .collect();
        self.watched = watched;
    }

    /// Adds or removes this registration; removal from a vanished object just fails.
    fn register(&self, call: Registration, object: AudioObjectId, selector: u32) -> OsStatus {
        // SAFETY: the callback is a static function and the client data is only an id.
        unsafe { call(object, &address(selector), changed, self.id as *mut c_void) }
    }
}

impl Drop for ProcessListeners {
    fn drop(&mut self) {
        lock_wakeups().remove(&self.id);
        let remove = AudioObjectRemovePropertyListener;
        for selector in &self.system {
            self.register(remove, SYSTEM_OBJECT, *selector);
        }
        for object in &self.watched {
            self.register(remove, *object, PROCESS_IS_RUNNING_INPUT);
        }
    }
}

fn lock_wakeups() -> std::sync::MutexGuard<'static, BTreeMap<usize, Wakeup>> {
    WAKEUPS.lock().unwrap_or_else(PoisonError::into_inner)
}

unsafe extern "C" fn changed(
    _object: AudioObjectId,
    count: u32,
    addresses: *const PropertyAddress,
    client: *mut c_void,
) -> OsStatus {
    let addresses = if addresses.is_null() {
        &[][..]
    } else {
        // SAFETY: the HAL passes `count` valid addresses.
        unsafe { slice::from_raw_parts(addresses, count as usize) }
    };
    if let Some(wakeup) = lock_wakeups().get(&(client as usize)) {
        if addresses
            .iter()
            .any(|address| address.selector == SERVICE_RESTARTED)
        {
            wakeup.restarted.store(true, Ordering::Release);
        }
        // A full queue already holds a pending wake-up, which is all a change needs.
        let _ = wakeup.changes.try_send(());
    }
    NO_ERROR
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectHasProperty(object: AudioObjectId, address: *const PropertyAddress) -> u8;
    fn AudioObjectGetPropertyDataSize(
        object: AudioObjectId,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> OsStatus;
    fn AudioObjectGetPropertyData(
        object: AudioObjectId,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> OsStatus;
    fn AudioObjectAddPropertyListener(
        object: AudioObjectId,
        address: *const PropertyAddress,
        listener: ListenerProc,
        client: *mut c_void,
    ) -> OsStatus;
    fn AudioObjectRemovePropertyListener(
        object: AudioObjectId,
        address: *const PropertyAddress,
        listener: ListenerProc,
        client: *mut c_void,
    ) -> OsStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const c_void);
}

unsafe extern "C" {
    fn proc_pidpath(pid: i32, buffer: *mut c_char, size: u32) -> i32;
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_the_parent_of_a_process() {
        let pid = i32::try_from(std::process::id()).expect("pid");
        let parent = i32::try_from(std::os::unix::process::parent_id()).expect("parent");
        assert_eq!(super::parent_pid(pid), Some(parent));
    }
}
