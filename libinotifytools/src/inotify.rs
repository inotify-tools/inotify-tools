//! Port of the original `inotifytools.cpp` and `stats.cpp`.  Storage the C
//! API hands out pointers to is allocated once and reused in place, so those
//! pointers stay valid exactly as long as they did in C.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::mem;
use std::ptr;
use std::time::{Duration, Instant};

use libc::{
    c_char, c_int, c_long, c_uint, pid_t, EACCES, EINVAL, ELOOP, EMSGSIZE, ENOENT, ENOTDIR,
};

use crate::cio::{cstring, errno, strerror};
use crate::consts::*;
#[cfg(target_os = "linux")]
use crate::fid::{self, FidKey};
use crate::sys;

/// Maximum length of strings produced by the printf-like functions.
pub const MAX_STRLEN: usize = 4096;
pub(crate) const MAX_EVENTS: usize = 4096;
/// `sizeof(struct inotify_event)`
const EVENT_SIZE: usize = 16;
const PATH_MAX: usize = libc::PATH_MAX as usize;
/// Size of the buffer holding filenames resolved from fanotify fids.
const FIDNAME_SIZE: usize = PATH_MAX + 512;

const WATCHES_SIZE_PATH: &[u8] = b"/proc/sys/fs/inotify/max_user_watches\0";
// Sic: the original library reads this (non-existent) file, so
// inotifytools_get_max_queued_events() always fails.  Kept for compatibility.
const QUEUE_SIZE_PATH: &[u8] = b"/proc/sys/fs/inotify/max_queued_watches\0";
const INSTANCES_PATH: &[u8] = b"/proc/sys/fs/inotify/max_user_instances\0";

pub(crate) const EMPTY: *const c_char = b"\0".as_ptr() as *const c_char;

#[cfg(target_os = "linux")]
type FidMap = BTreeMap<FidKey, u64>;
#[cfg(not(target_os = "linux"))]
type FidMap = BTreeMap<Vec<u8>, u64>;

/// Print a diagnostic in the format of the C library's `niceassert()` when
/// `cond` is false.  Evaluates to `cond`.
macro_rules! niceassert {
    ($cond:expr, $condstr:expr, $msg:expr) => {{
        let c: bool = $cond;
        if !c {
            nice_fail(line!(), $condstr, $msg);
        }
        c
    }};
}

fn nice_fail(line: u32, condstr: &str, msg: &str) {
    let tail = if msg.is_empty() { ".".to_string() } else { format!(": {}", msg) };
    ceprint!("inotifytools.rs:", line, " assertion ( ", condstr, " ) failed", tail, "\n");
}

/// A string that may contain any byte including NUL; layout-compatible with
/// the C `struct nstring`.
#[repr(C)]
pub struct NString {
    pub buf: [u8; MAX_STRLEN],
    pub len: c_uint,
}

impl NString {
    pub fn new() -> Box<NString> {
        Box::new(NString { buf: [0; MAX_STRLEN], len: 0 })
    }

    /// The valid contents (`len` bytes, clamped to the buffer size).
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..(self.len as usize).min(MAX_STRLEN)]
    }
}

/// An inotify event (also used for fanotify events converted to inotify
/// form).  `name` holds the bytes of the name up to (excluding) the first
/// NUL; `len` is the raw `inotify_event.len` field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub wd: i32,
    pub mask: u32,
    pub cookie: u32,
    pub len: u32,
    pub name: Vec<u8>,
}

/// Per-watch (or total) event counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WatchStats {
    pub access: u32,
    pub modify: u32,
    pub attrib: u32,
    pub close_write: u32,
    pub close_nowrite: u32,
    pub open: u32,
    pub moved_from: u32,
    pub moved_to: u32,
    pub create: u32,
    pub delete: u32,
    pub delete_self: u32,
    pub unmount: u32,
    pub move_self: u32,
    pub total: u32,
}

impl WatchStats {
    /// The counter for a single event, or `total` for 0.  `None` for
    /// anything else (the C `stat_ptr()` returning NULL).
    pub fn get(&self, event: i32) -> Option<u32> {
        Some(match event {
            IN_ACCESS => self.access,
            IN_MODIFY => self.modify,
            IN_ATTRIB => self.attrib,
            IN_CLOSE_WRITE => self.close_write,
            IN_CLOSE_NOWRITE => self.close_nowrite,
            IN_OPEN => self.open,
            IN_MOVED_FROM => self.moved_from,
            IN_MOVED_TO => self.moved_to,
            IN_CREATE => self.create,
            IN_DELETE => self.delete,
            IN_DELETE_SELF => self.delete_self,
            IN_UNMOUNT => self.unmount,
            IN_MOVE_SELF => self.move_self,
            0 => self.total,
            _ => return None,
        })
    }

    fn record(&mut self, mask: u32) {
        let m = mask as i32;
        let inc = |c: &mut u32, flag: i32| {
            if m & flag != 0 {
                *c = c.wrapping_add(1);
            }
        };
        inc(&mut self.access, IN_ACCESS);
        inc(&mut self.modify, IN_MODIFY);
        inc(&mut self.attrib, IN_ATTRIB);
        inc(&mut self.close_write, IN_CLOSE_WRITE);
        inc(&mut self.close_nowrite, IN_CLOSE_NOWRITE);
        inc(&mut self.open, IN_OPEN);
        inc(&mut self.moved_from, IN_MOVED_FROM);
        inc(&mut self.moved_to, IN_MOVED_TO);
        inc(&mut self.create, IN_CREATE);
        inc(&mut self.delete, IN_DELETE);
        inc(&mut self.delete_self, IN_DELETE_SELF);
        inc(&mut self.unmount, IN_UNMOUNT);
        inc(&mut self.move_self, IN_MOVE_SELF);
        self.total = self.total.wrapping_add(1);
    }
}

/// An opaque reference to a watch, see
/// [`Inotifytools::watches_sorted_by_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchRef(u64);

/// Where the path of an event comes from; see
/// [`Inotifytools::filename_from_event`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventPath {
    /// The full filename recorded for the event's watch (for fanotify this
    /// may already include the event's file name).
    pub filename: Vec<u8>,
    /// Length of the directory part of `filename`.
    pub dirnamelen: usize,
    /// Name of the file within the directory (may be empty).
    pub eventname: Vec<u8>,
}

impl EventPath {
    /// The watched directory (or file) part: `filename[..dirnamelen]`.
    pub fn dirname(&self) -> &[u8] {
        &self.filename[..self.dirnamelen.min(self.filename.len())]
    }
}

pub(crate) struct Watch {
    fid: Option<Vec<u8>>,
    filename: CString,
    wd: i32,
    dirf: c_int,
    stats: WatchStats,
    /// To recognize the file after a rename.
    file: Option<(u64, u64)>,
    /// Device and inode of what the kernel watches, `None` if not sure.
    target: Option<(u64, u64)>,
    /// The kernel sent `IN_IGNORED`; only the statistics are still used.
    dropped: bool,
    /// The round in which its filename was found to be right, see `settle_filenames`.
    settled: u64,
}

impl Watch {
    fn has_watched_parent(&self, names: &BTreeMap<Vec<u8>, u64>) -> bool {
        let name = self.filename.to_bytes();
        let dir = name.strip_suffix(b"/").unwrap_or(name).iter().rposition(|&c| c == b'/');
        dir.map_or(false, |i| names.contains_key(&name[..=i]))
    }

    fn is_at(&self, path: &[u8]) -> bool {
        self.file.is_some() && self.file == file_id(path, false)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.dirf != 0 {
            unsafe {
                libc::close(self.dirf);
            }
        }
    }
}

struct Regex(Box<sys::regex_t>);

impl Drop for Regex {
    fn drop(&mut self) {
        unsafe { sys::regfree(&mut *self.0) }
    }
}

/// How widely a fanotify watch applies.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum WatchScope {
    /// Mark the file or directory itself.
    #[default]
    Inode,
    /// Mark the whole filesystem.
    Filesystem,
    /// Mark the mount that contains the path.
    Mount,
}

impl WatchScope {
    #[cfg(target_os = "linux")]
    fn mark_type(self) -> u32 {
        match self {
            WatchScope::Inode => fid::FAN_MARK_INODE,
            WatchScope::Filesystem => fid::FAN_MARK_FILESYSTEM,
            WatchScope::Mount => fid::FAN_MARK_MOUNT,
        }
    }

    /// Name used in error messages. Inode watches use a different message.
    pub fn name(self) -> &'static str {
        match self {
            WatchScope::Mount => "mount",
            WatchScope::Filesystem => "filesystem",
            WatchScope::Inode => "inode",
        }
    }

    /// Events selected when `--event` is omitted.
    pub fn default_events(self) -> i32 {
        match self {
            WatchScope::Mount => FAN_ALL_EVENTS,
            WatchScope::Filesystem => FS_ALL_EVENTS,
            WatchScope::Inode => IN_ALL_EVENTS,
        }
    }
}

/// Handle holding all libinotifytools state.
pub struct Inotifytools {
    fd: c_int,
    recursive_watch: c_int,
    collect_stats: bool,
    error: c_int,
    initialized: bool,
    verbosity: c_int,
    fanotify_mode: bool,
    scope: WatchScope,
    /// `AT_HANDLE_FID` for an inode watch when the kernel supports it, otherwise 0.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    at_handle_fid: c_int,
    self_pid: pid_t,
    /// How often to repeat `inotify_add_watch()` if it fails with `ENOENT`
    /// although the directory exists, as it can on FreeBSD.
    pub watch_retries: u32,

    watches: HashMap<u64, Box<Watch>>,
    next_id: u64,
    next_fanotify_wd: i32,
    by_wd: BTreeMap<i32, u64>,
    /// Watches missing from `by_wd`, such as a second name for the same file.
    extra_ids: BTreeSet<(i32, u64)>,
    by_fid: FidMap,
    by_filename: BTreeMap<Vec<u8>, u64>,
    /// Filename that a rename gave to another watch: the watch that had it, and
    /// where the other one came from.
    displaced: BTreeMap<Vec<u8>, (u64, Vec<u8>)>,
    /// Watches renamed by the last `replace_filename`.
    last_moved: BTreeSet<u64>,
    /// Filenames found to be right in an earlier round aren't trusted anymore.
    settle_round: u64,
    /// First new watch to check, or zero to check all filenames after a rename.
    check_from: u64,
    /// How many bytes may still be read, see `only_queued`.
    read_limit: Option<usize>,

    /// strftime format for `%T`; like the original, "" still counts as set.
    timefmt: Option<Vec<u8>>,
    regex: Option<Regex>,
    invert_regexp: bool,
    totals: WatchStats,

    // evbuf: first half raw kernel data, second half fanotify events
    // converted to inotify form.
    evbuf: Box<[u32]>,
    first_byte: i32,
    bytes: isize,
    this_bytes: isize,
    ret_off: usize,
    /// Watch to count the last event for, if it isn't the one with its path.
    count_wd: Option<i32>,
    /// Watch with a path only for the last event, forgotten on the next read.
    event_watch: Option<u64>,
    /// Descriptor from the last `IN_IGNORED`, forgotten on the next read.
    ignored_wd: Option<i32>,

    // Storage handed out by pointer through the C API.
    evstr: Box<[u8; 1024]>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fidname: Box<[u8; FIDNAME_SIZE]>,
    print_out: Option<Box<NString>>,
}

impl Drop for Inotifytools {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl Default for Inotifytools {
    fn default() -> Self {
        Self::new()
    }
}

impl Inotifytools {
    /// Create an uninitialised handle; call [`Inotifytools::init`] next.
    pub fn new() -> Self {
        Inotifytools {
            fd: -1,
            recursive_watch: 0,
            collect_stats: false,
            error: 0,
            initialized: false,
            verbosity: 0,
            fanotify_mode: false,
            scope: WatchScope::Inode,
            at_handle_fid: 0,
            self_pid: 0,
            // Limited in case the error has another reason and stays.
            watch_retries: if cfg!(target_os = "freebsd") { 10_000 } else { 0 },
            watches: HashMap::new(),
            next_id: 1,
            next_fanotify_wd: 0,
            by_wd: BTreeMap::new(),
            extra_ids: BTreeSet::new(),
            by_fid: BTreeMap::new(),
            by_filename: BTreeMap::new(),
            displaced: BTreeMap::new(),
            last_moved: BTreeSet::new(),
            settle_round: 1,
            check_from: 0,
            read_limit: None,
            timefmt: None,
            regex: None,
            invert_regexp: false,
            totals: WatchStats::default(),
            evbuf: vec![0u32; 2 * MAX_EVENTS * EVENT_SIZE / 4].into_boxed_slice(),
            first_byte: 0,
            bytes: 0,
            this_bytes: 0,
            ret_off: 0,
            count_wd: None,
            event_watch: None,
            ignored_wd: None,
            evstr: Box::new([0; 1024]),
            fidname: Box::new([0; FIDNAME_SIZE]),
            print_out: Some(NString::new()),
        }
    }

    // ----------------------------------------------------------------
    // Initialisation
    // ----------------------------------------------------------------

    /// Initialise inotify, or with `fanotify`, a fanotify group covering
    /// `watch_scope`.  Returns false on failure; see [`Inotifytools::error`].
    pub fn init(&mut self, fanotify: bool, watch_scope: WatchScope, verbose: c_int) -> bool {
        if self.initialized {
            return true;
        }

        self.error = 0;
        self.verbosity = verbose;
        self.scope = watch_scope;
        if fanotify {
            #[cfg(target_os = "linux")]
            unsafe {
                self.self_pid = libc::getpid();
                self.fanotify_mode = true;
                // Inode watches only need identity, which overlayfs can encode
                // with AT_HANDLE_FID. Assume the flag works until a call rejects it.
                self.at_handle_fid =
                    if watch_scope == WatchScope::Inode { fid::AT_HANDLE_FID } else { 0 };
                self.fd = libc::fanotify_init(fid::FAN_REPORT_FID | fid::FAN_REPORT_DFID_NAME, 0);
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = watch_scope;
                self.fd = -1;
                crate::cio::set_errno(EINVAL);
            }
        } else {
            self.fanotify_mode = false;
            self.fd = unsafe { sys::inotify_init() };
        }
        if self.fd < 0 {
            self.error = errno();
            return false;
        }

        self.collect_stats = false;
        self.initialized = true;
        self.by_wd.clear();
        self.by_fid.clear();
        self.by_filename.clear();
        self.timefmt = None;
        true
    }

    /// Ignore fanotify events from the current process. Call this after a fork,
    /// since [`Inotifytools::init`] keeps the pid of the process it runs in.
    pub fn update_self_pid(&mut self) {
        self.self_pid = unsafe { libc::getpid() };
    }

    /// Same as `init(false, WatchScope::Inode, 0)`.
    pub fn initialize(&mut self) -> bool {
        self.init(false, WatchScope::Inode, 0)
    }

    /// Close inotify and free all watches.  [`Inotifytools::init`] must be
    /// called again before further use.
    pub fn cleanup(&mut self) {
        if !self.initialized {
            return;
        }

        self.initialized = false;
        unsafe {
            libc::close(self.fd);
        }
        self.collect_stats = false;
        self.error = 0;
        self.timefmt = None;
        self.regex = None;
        // Descriptors start over, so unread events must not reach a new session.
        self.first_byte = 0;
        self.read_limit = None;
        self.ignored_wd = None;
        self.event_watch = None;

        self.by_wd.clear();
        self.by_fid.clear();
        self.by_filename.clear();
        self.extra_ids.clear();
        self.displaced.clear();
        self.last_moved.clear();
        self.watches.clear();
    }

    /// The last error which occurred (an `errno` value).
    pub fn error(&self) -> c_int {
        self.error
    }

    /// Whether the handle is in fanotify mode.
    pub fn fanotify_mode(&self) -> bool {
        self.fanotify_mode
    }

    // ----------------------------------------------------------------
    // Watch bookkeeping
    // ----------------------------------------------------------------

    fn watch_from_wd(&self, wd: i32) -> Option<u64> {
        self.by_wd.get(&wd).copied()
    }

    /// Like `watch_from_wd`, but not for a path of only the last event.
    fn real_watch_from_wd(&self, wd: i32) -> Option<u64> {
        self.watch_from_wd(wd).filter(|&id| Some(id) != self.event_watch)
    }

    #[cfg(target_os = "linux")]
    fn watch_from_fid(&self, f: &[u8]) -> Option<u64> {
        self.by_fid.get(&FidKey::new(f)).copied()
    }

    /// The watch of a file, or one of a symlink, see `fid::SYMLINK`.
    #[cfg(target_os = "linux")]
    fn watch_from_file(&self, f: &[u8]) -> Option<u64> {
        self.watch_from_fid(f).or_else(|| {
            let mut f = f.to_vec();
            f.resize(f.len().max(fid::FID_HDR), 0);
            fid::set_info_type(&mut f, fid::SYMLINK);
            self.watch_from_fid(&f)
        })
    }

    fn watch_from_filename(&self, filename: &[u8]) -> Option<u64> {
        self.by_filename.get(filename).copied()
    }

    fn assert_init(&self) {
        niceassert!(self.initialized, "initialized", "inotifytools_initialize not called yet");
    }

    fn watch(&self, id: u64) -> &Watch {
        &self.watches[&id]
    }

    /// Register a new watch.  Like the original red-black tree insertion, an
    /// existing entry with the same key in any index is kept (not replaced),
    /// except for a filename that now belongs to another inotify watch.
    /// Returns the watch descriptor assigned.
    fn create_watch(
        &mut self,
        wd: i32,
        fid: Option<Vec<u8>>,
        filename: &[u8],
        dirf: c_int,
    ) -> Option<i32> {
        if wd < 0 {
            return None;
        }
        // fanotify has no watch descriptors; hand out unique positive ones.
        let wd = if wd != 0 {
            wd
        } else {
            loop {
                self.next_fanotify_wd = self.next_fanotify_wd.wrapping_add(1);
                if self.next_fanotify_wd <= 0 {
                    self.next_fanotify_wd = 1;
                }
                if !self.by_wd.contains_key(&self.next_fanotify_wd) {
                    break self.next_fanotify_wd;
                }
            }
        };

        let id = self.next_id;
        self.next_id += 1;
        let w = Box::new(Watch {
            // A rename moves a symlink, not its target.
            file: if fid.is_none() { file_id(filename, false) } else { None },
            fid,
            filename: cstring(filename),
            target: None,
            wd,
            dirf,
            dropped: false,
            settled: 0,
            stats: WatchStats::default(),
        });

        let mut inserted = false;
        if let Entry::Vacant(e) = self.by_wd.entry(wd) {
            e.insert(id);
            inserted = true;
        }
        #[cfg(target_os = "linux")]
        if let Some(f) = &w.fid {
            if let Entry::Vacant(e) = self.by_fid.entry(FidKey::new(f)) {
                e.insert(id);
                inserted = true;
            }
        }
        // A path only for the last event must not take the name of a real watch.
        let event_only = self.fanotify_mode && w.fid.is_none();
        let name = w.filename.to_bytes();
        let holder = self.watch_from_filename(name).map(|id| self.watch(id).wd);
        if !event_only && holder.map_or(true, |old| w.fid.is_none() && old != wd) {
            self.take_filename(name, id, None);
            inserted = true;
        }
        if inserted {
            if self.watch_from_wd(wd) != Some(id) {
                self.extra_ids.insert((wd, id));
            }
            self.watches.insert(id, w);
        }
        Some(wd)
    }

    /// Give a filename to a new watch, or to one renamed `from` another name.
    /// A watch that only had this name is freed, unless it can still be the
    /// other half of an exchange.
    fn take_filename(&mut self, name: &[u8], id: u64, from: Option<Vec<u8>>) {
        if let Some((old, _)) = self.displaced.remove(name) {
            self.free_second_name(old);
        }
        if let Some(old) = self.by_filename.insert(name.to_vec(), id) {
            if let Some(from) = from {
                self.displaced.insert(name.to_vec(), (old, from));
            } else {
                self.free_second_name(old);
            }
        }
    }

    fn free_second_name(&mut self, id: u64) {
        if self.extra_ids.remove(&(self.watch(id).wd, id)) {
            self.watches.remove(&id);
        }
    }

    /// The watch to rename when the one at a filename moves to `newname`.  When
    /// two files are exchanged, the second rename is about the displaced watch,
    /// unless the file just moved back.  Later renames can be on disk already, or
    /// happen between two checks, so the first one is repeated.
    fn moved_watch(&self, id: u64, newname: &[u8]) -> u64 {
        let name = self.watch(id).filename.to_bytes();
        match self.displaced.get(name) {
            // After the first half of an exchange, nothing has the old name.
            Some((other, from))
                if from == newname
                    && !self.by_filename.contains_key(newname)
                    && !self.watch(*other).dropped
                    && (!self.watch(id).is_at(newname)
                        || self.watch(*other).is_at(name)
                        || !self.watch(id).is_at(newname)) =>
            {
                *other
            }
            _ => id,
        }
    }

    /// A watch leaves its filename, so no exchange of that name can follow.
    fn forget_displaced(&mut self, id: u64) {
        let name = self.watches[&id].filename.to_bytes();
        match self.displaced.get(name).map(|d| d.0) {
            Some(old) if old == id => {
                self.displaced.remove(name);
            }
            Some(old) if self.by_filename.get(name) == Some(&id) => {
                self.displaced.remove(name);
                self.free_second_name(old);
            }
            _ => {}
        }
    }

    /// Remove a watch from all indexes (by key, like the original) and
    /// destroy it.
    fn destroy_watch(&mut self, id: u64) {
        if !self.watches.contains_key(&id) {
            return; // freed together with another name of the file
        }
        self.forget_displaced(id);
        let w = self.watch(id);
        let (wd, name) = (w.wd, w.filename.to_bytes().to_vec());
        self.extra_ids.remove(&(wd, id));
        self.by_wd.remove(&wd);
        #[cfg(target_os = "linux")]
        if let Some(f) = &self.watch(id).fid {
            let key = FidKey::new(f);
            self.by_fid.remove(&key);
        }
        // A newer watch may have taken over the name.
        if self.by_filename.get(&name) == Some(&id) {
            self.by_filename.remove(&name);
        }
        self.watches.remove(&id);
    }

    /// All watches of a descriptor, one for each name.
    fn watches_from_wd(&self, wd: i32) -> Vec<u64> {
        let extra = self.extra_ids.range((wd, 0)..=(wd, u64::MAX)).map(|&(_, id)| id);
        self.watch_from_wd(wd).into_iter().chain(extra).collect()
    }

    /// Forget the watch the kernel dropped with the last `IN_IGNORED`.
    fn drop_ignored_watch(&mut self) {
        if let Some(wd) = self.ignored_wd.take() {
            // The final statistics still list deleted files.
            if !self.collect_stats {
                for id in self.watches_from_wd(wd) {
                    self.destroy_watch(id);
                }
            }
        }
    }

    fn remove_inotify_watch(&mut self, id: u64) -> bool {
        self.error = 0;
        let w = self.watch(id);
        // There is no kernel object representing the watch with fanotify.
        if w.fid.is_some() {
            return false;
        }
        let status = unsafe { sys::inotify_rm_watch(self.fd, w.wd) };
        if status < 0 {
            ceprint!("Failed to remove watch on ", w.filename, ": ", strerror(status), "\n");
            self.error = status;
            return false;
        }
        true
    }

    fn rename_watch(&mut self, id: u64, newname: &[u8]) {
        self.forget_displaced(id);
        let old = self.watch(id).filename.to_bytes().to_vec();
        if self.by_filename.get(&old) == Some(&id) {
            self.by_filename.remove(&old);
        }
        let newname = cstring(newname);
        if self.fanotify_mode || self.watch(id).dropped {
            self.by_filename.entry(newname.to_bytes().to_vec()).or_insert(id);
        } else {
            // The rename replaced any file that had this name.
            self.take_filename(newname.to_bytes(), id, Some(old));
        }
        self.watches.get_mut(&id).unwrap().filename = newname;
    }

    /// Filename recorded for a watch (resolving fanotify filesystem watch
    /// fids).  The pointer stays valid until the watch is removed, renamed or
    /// forgotten after `IN_IGNORED`, or, for resolved fids, until the next
    /// resolution.  A path of only the last event is valid until the next read.
    fn filename_from_watch_id(&mut self, id: u64) -> *const c_char {
        let w = self.watch(id);
        if w.fid.is_none() || self.scope == WatchScope::Inode {
            return w.filename.as_ptr();
        }
        #[cfg(target_os = "linux")]
        {
            let f = w.fid.clone().unwrap();
            // The filename of a directory watch always ends with '/'. Do not
            // use the last event, it may describe another watch.
            let is_dir = w.filename.as_bytes().ends_with(b"/");
            if let Some(p) = self.filename_from_fid(&f, &[], &mut false, is_dir) {
                if unsafe { *p } != 0 {
                    return p;
                }
                // ESTALE: the directory is already gone. Keep the cached
                // pathname unchanged; deletion belongs in the event mask.
            }
        }
        self.watch(id).filename.as_ptr()
    }

    /// `inotifytools_filename_from_watch()` for an arbitrary (possibly
    /// bogus) watch pointer.
    pub(crate) fn filename_from_watch_ptr(&mut self, p: *const Watch) -> *const c_char {
        if p.is_null() {
            return EMPTY;
        }
        let id = self.watches.iter().find(|(_, w)| ptr::eq(&***w, p)).map(|(id, _)| *id);
        match id {
            Some(id) => self.filename_from_watch_id(id),
            None => EMPTY,
        }
    }

    pub(crate) fn filename_from_wd_ptr(&mut self, wd: i32) -> *const c_char {
        self.assert_init();
        if wd == 0 {
            return EMPTY;
        }
        match self.watch_from_wd(wd) {
            Some(id) => self.filename_from_watch_id(id),
            None => EMPTY,
        }
    }

    /// Get the filename used to establish a watch (empty if `wd` is not a
    /// watch descriptor).
    pub fn filename_from_wd(&mut self, wd: i32) -> Vec<u8> {
        let p = self.filename_from_wd_ptr(wd);
        unsafe { CStr::from_ptr(p) }.to_bytes().to_vec()
    }

    /// Whether every filename of `wd` matches and is known to be right for the event that is
    /// handled now.  A rename above the listed directories isn't noticed.
    pub fn filenames_match(&self, wd: i32, matches: impl Fn(&[u8]) -> bool) -> bool {
        // The path could have been replaced while the watch was being added.
        let target = self.file_from_wd(wd);
        target.is_some()
            && self.watches_from_wd(wd).iter().all(|&id| {
                let watch = self.watch(id);
                let name = watch.filename.to_bytes();
                matches(name) && watch.file == target && self.is_followed(id) && watch.is_at(name)
            })
    }

    /// Whether renames in the directory `wd` can be followed.  If it's known by another name,
    /// they are missed.
    pub fn renames_match(&self, wd: i32) -> bool {
        self.watches_from_wd(wd).iter().all(|&id| self.is_followed(id))
    }

    fn is_followed(&self, id: u64) -> bool {
        let name = self.watch(id).filename.to_bytes();
        // Without the name, `replace_filename` misses it.
        self.by_filename.get(name) == Some(&id) && self.renames_are_seen(name)
    }

    /// Whether the watch at `name` and all directories above it are settled, up to the first one
    /// that was asked for.  A gap means that a directory in between was lost, so what is below it
    /// can be moved unnoticed.
    fn renames_are_seen(&self, name: &[u8]) -> bool {
        let dirs = (0..name.len()).rev().filter(|&i| name[i] == b'/').map(|i| &name[..=i]);
        let mut settled = dirs.map(|dir| {
            let id = self.by_filename.get(dir);
            id.map(|&id| self.watch(id).settled == self.settle_round)
        });
        settled.by_ref().take_while(|s| s.is_some()).all(|s| s == Some(true))
            && settled.all(|s| s.is_none())
    }

    /// Find out which filenames are right.  Events can be read long after they happened, so
    /// that's only certain while none is waiting.
    pub fn settle_filenames(&mut self) {
        if self.check_from == self.next_id || self.fanotify_mode || self.first_byte != 0 {
            return;
        }
        let mut pfd = libc::pollfd { fd: self.fd, events: libc::POLLIN, revents: 0 };
        let mut pending = || unsafe { libc::poll(&mut pfd, 1, 0) } != 0;
        // Even skipping settled watches can delay a new watch in a large tree.
        // Check the queue in batches to avoid a system call for every skipped watch.
        const BATCH: usize = 512;
        let mut checked = 0;
        let mut check = |w: &mut Watch| {
            if checked % BATCH == 0 && pending() {
                return false;
            }
            checked += 1;
            if w.settled == self.settle_round {
                return true;
            }
            let name = w.filename.to_bytes();
            // At the root, follow a listed symlink. Below another watch, moving
            // the link itself isn't reported as a directory move.
            let len = name.iter().rposition(|&c| c != b'/').map_or(name.len(), |i| i + 1);
            let right = w.is_at(&name[..len])
                || (!w.has_watched_parent(&self.by_filename) && w.is_at(name));
            // A new directory may need a watch now. Resume when the queue drains.
            if pending() {
                return false;
            }
            if right {
                w.settled = self.settle_round;
            }
            true
        };
        let done = if self.check_from == 0 {
            self.watches.values_mut().all(|w| check(w))
        } else {
            // Adding a directory doesn't change any of the old names.
            (self.check_from..self.next_id)
                .all(|id| self.watches.get_mut(&id).map_or(true, |w| check(w)))
        };
        if done {
            self.check_from = self.next_id;
        }
    }

    /// The directory above a listed one isn't watched, so only the listed one tells that it was
    /// renamed.
    fn moved_itself(&mut self, wd: i32) {
        if !self
            .watches_from_wd(wd)
            .iter()
            .all(|&id| self.watch(id).has_watched_parent(&self.by_filename))
        {
            self.filenames_unsure();
        }
    }

    /// A directory can lose its watch when it moves out and still have watched children.
    pub fn moving_directory(&mut self, name: &[u8]) -> bool {
        use std::ops::Bound::{Included, Unbounded};
        let mut names = self.by_filename.range::<[u8], _>((Included(name), Unbounded));
        match names.next() {
            Some((first, _)) if first == name => true,
            Some((first, _)) if first.starts_with(name) => {
                self.filenames_unsure();
                false
            }
            _ => false,
        }
    }

    /// Something was renamed in a way that can't be followed.
    pub fn filenames_unsure(&mut self) {
        self.settle_round += 1;
        self.check_from = 0;
    }

    /// The watch filename and length of its directory part for an event.
    pub(crate) fn dirname_from_event_ptr(&mut self, wd: i32) -> (*const c_char, usize) {
        let filename = self.filename_from_wd_ptr(wd);
        let s = unsafe { CStr::from_ptr(filename) }.to_bytes();
        // Split dirname from filename for fanotify event
        let dirsep = if self.fanotify_mode { s.iter().rposition(|&c| c == b'/') } else { None };
        match dirsep {
            None => (filename, s.len()),
            Some(i) => (filename, i + 1),
        }
    }

    /// Returns (filename, dirnamelen, offset of the event name within
    /// filename, if it comes from there rather than from the event).
    pub(crate) fn filename_from_event_ptr(
        &mut self,
        wd: i32,
    ) -> (*const c_char, usize, Option<usize>) {
        let (f, dl) = self.dirname_from_event_ptr(wd);
        let s = unsafe { CStr::from_ptr(f) }.to_bytes();
        // On fanotify watch, filename includes event->name
        let off = if s.len() > dl { Some(dl) } else { None };
        (f, dl, off)
    }

    /// Get the watched path and file name of an event.
    pub fn filename_from_event(&mut self, ev: &Event) -> EventPath {
        let (f, dirnamelen, off) = self.filename_from_event_ptr(ev.wd);
        let filename = unsafe { CStr::from_ptr(f) }.to_bytes().to_vec();
        let eventname = match off {
            Some(o) => filename[o..].to_vec(),
            None if ev.len > 0 => ev.name.clone(),
            None => Vec::new(),
        };
        EventPath { filename, dirnamelen, eventname }
    }

    /// Device and inode of the file that an inotify watch is for, also after
    /// the file was renamed. `None` if its path led to another file while the
    /// watch was set up.
    pub fn file_from_wd(&self, wd: i32) -> Option<(u64, u64)> {
        self.watch(self.watch_from_wd(wd)?).target
    }

    /// Get the directory path of an event on a directory ("dir/name/"), or
    /// `None` for events not on a directory.
    pub fn dirpath_from_event(&mut self, ev: &Event) -> Option<Vec<u8>> {
        let filename = self.filename_from_wd(ev.wd);
        if filename.is_empty() || ev.mask as i32 & IN_ISDIR == 0 {
            return None;
        }
        // fanotify watch->filename includes the name, so no need to add the
        // event->name again.
        let name: &[u8] = if self.fanotify_mode { b"" } else { &ev.name };
        Some(cat!(filename, name, "/"))
    }

    /// Get the watch descriptor for a filename (the name used to establish
    /// the watch), or -1.
    pub fn wd_from_filename(&self, filename: &[u8]) -> c_int {
        self.assert_init();
        if filename.is_empty() {
            return -1;
        }
        match self.watch_from_filename(filename) {
            Some(id) => self.watch(id).wd,
            None => -1,
        }
    }

    /// Set the filename for a watch descriptor.
    pub fn set_filename_by_wd(&mut self, wd: i32, filename: &[u8]) {
        self.assert_init();
        if let Some(id) = self.real_watch_from_wd(wd) {
            self.rename_watch(id, filename);
        }
    }

    /// Set the filename for the watch with a particular existing filename.
    pub fn set_filename_by_filename(&mut self, oldname: &[u8], newname: &[u8]) {
        if let Some(id) = self.watch_from_filename(oldname) {
            self.rename_watch(self.moved_watch(id, newname), newname);
        }
    }

    /// Replace a filename prefix on all watches (e.g. after a directory was
    /// moved).  Only whole path components match, unless `oldname` ends with
    /// '/'.
    pub fn replace_filename(&mut self, oldname: &[u8], newname: &[u8]) {
        if oldname.is_empty() || newname.is_empty() {
            return;
        }
        let entries: Vec<u64> = self.by_filename.values().copied().collect();
        let last_moved = mem::take(&mut self.last_moved);
        let mut exchange = false;
        let mut unsure = false;
        for id in entries {
            let w = match self.watches.get(&id) {
                Some(v) => v,
                None => {
                    continue;
                }
            };
            let cur = w.filename.to_bytes();
            // Renaming "proj" doesn't rename its neighbour "proj-old".
            let inside =
                oldname.ends_with(b"/") || matches!(cur.get(oldname.len()), None | Some(b'/'));
            if cur.starts_with(oldname) && inside && cur != newname {
                let name = cat!(newname, &cur[oldname.len()..]);
                let moved = self.moved_watch(id, &name);
                // Two moves of the same watch can be an exchange, even when
                // the other directory wasn't watched.
                unsure |= moved != id || (self.check_from == 0 && last_moved.contains(&id));
                // When folders are exchanged, files that came with the first
                // rename stay, unless something else was renamed in between.
                exchange |= moved != id && last_moved.contains(&id);
                if moved != id || !exchange || !last_moved.contains(&id) {
                    self.rename_watch(moved, &name);
                    self.last_moved.insert(moved);
                }
            }
        }
        self.check_from = 0;
        if unsure {
            self.filenames_unsure();
        }
    }

    fn remove_watch(&mut self, id: Option<u64>) -> bool {
        self.assert_init();
        let id = match id {
            Some(id) => id,
            None => return true,
        };
        if !self.remove_inotify_watch(id) {
            return false;
        }
        for id in self.watches_from_wd(self.watch(id).wd) {
            self.destroy_watch(id);
        }
        true
    }

    /// Remove a watch by watch descriptor.  Returns true on success or if
    /// the watch does not exist.
    pub fn remove_watch_by_wd(&mut self, wd: i32) -> bool {
        self.remove_watch(self.real_watch_from_wd(wd))
    }

    /// Remove a watch by the filename used to establish it.
    pub fn remove_watch_by_filename(&mut self, filename: &[u8]) -> bool {
        self.remove_watch(self.watch_from_filename(filename))
    }

    /// Number of watches set up.
    pub fn get_num_watches(&self) -> c_int {
        self.by_filename.len() as c_int
    }

    // ----------------------------------------------------------------
    // Setting up watches
    // ----------------------------------------------------------------

    /// Set up a watch on a file.
    pub fn watch_file(&mut self, filename: &[u8], events: i32) -> bool {
        self.watch_files(&[filename], events)
    }

    /// Set up watches on a list of files.
    pub fn watch_files(&mut self, filenames: &[&[u8]], events: i32) -> bool {
        self.assert_init();
        self.error = 0;
        #[allow(unused_mut)]
        let mut events = events;

        for &fname in filenames {
            let cpath = cstring(fname);
            let fname = cpath.to_bytes();
            let follow = events & IN_DONT_FOLLOW == 0;
            let target = if self.fanotify_mode { None } else { file_id(fname, follow) };
            let wd: c_int;
            if self.fanotify_mode {
                #[cfg(target_os = "linux")]
                {
                    let mut flags = fid::FAN_MARK_ADD | self.scope.mark_type();
                    // Note: like the original, IN_DONT_FOLLOW is only honoured
                    // for the first file of the list.
                    if events & IN_DONT_FOLLOW != 0 {
                        events &= !IN_DONT_FOLLOW;
                        flags |= fid::FAN_MARK_DONT_FOLLOW;
                    }
                    let mask = (events | fid::FAN_EVENT_ON_CHILD) as i64 as u64;
                    wd = unsafe {
                        libc::fanotify_mark(self.fd, flags, mask, libc::AT_FDCWD, cpath.as_ptr())
                    };
                }
                #[cfg(not(target_os = "linux"))]
                {
                    wd = -1;
                }
            } else {
                wd = self.add_watch(&cpath, events);
            }
            if wd < 0 {
                if wd == -1 {
                    self.error = errno();
                } else {
                    ceprint!(
                        "Failed to watch ",
                        fname,
                        ": returned wd was ",
                        wd,
                        " (expected -1 or >0 )"
                    );
                }
                return false;
            }

            // Always end filename with / if it is a directory
            let (filename, dirname): (Vec<u8>, Option<Vec<u8>>) = if !isdir(fname) {
                (fname.to_vec(), None)
            } else if fname.last() == Some(&b'/') {
                (fname.to_vec(), Some(fname.to_vec()))
            } else {
                let d = cat!(fname, "/");
                (d.clone(), Some(d))
            };

            #[allow(unused_mut)]
            let mut fidv: Option<Vec<u8>> = None;
            #[allow(unused_mut)]
            let mut dirf: c_int = 0;
            #[cfg(target_os = "linux")]
            if wd == 0 {
                match self.fanotify_encode_fid(&cpath, dirname.as_deref(), follow) {
                    Some((f, d)) => {
                        fidv = Some(f);
                        dirf = d;
                    }
                    None => return false,
                }
            }
            let _ = &dirname;
            self.create_watch(wd, fidv, &filename, dirf);
            if let Some(id) = self.watch_from_wd(wd) {
                let same = target.is_some() && target == file_id(fname, follow);
                self.watches.get_mut(&id).unwrap().target = target.filter(|_| same);
            }
        }

        true
    }

    /// `inotify_add_watch()`, which on FreeBSD looks up each name in a
    /// directory and fails with `ENOENT` if one is deleted in the meantime.
    fn add_watch(&self, path: &CStr, events: i32) -> c_int {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::path::Path::new(std::ffi::OsStr::from_bytes(path.to_bytes()));
        let mut retries = self.watch_retries;
        loop {
            let wd = unsafe { sys::inotify_add_watch(self.fd, path.as_ptr(), events as u32) };
            if wd != -1 || retries == 0 || errno() != ENOENT {
                return wd;
            }
            if !dir.is_dir() {
                crate::cio::set_errno(ENOENT);
                return wd;
            }
            retries -= 1;
        }
    }

    /// Encode `path` with `name_to_handle_at`, setting `self.error` on
    /// failure. On return `handle[0]` is the handle length, or the required
    /// size when the buffer was too small.
    #[cfg(target_os = "linux")]
    fn name_to_handle(
        &mut self,
        path: &CStr,
        handle: &mut [u32],
        mount_id: &mut c_int,
        follow: bool,
    ) -> c_int {
        let flags = self.at_handle_fid;
        let follow = if follow { libc::AT_SYMLINK_FOLLOW } else { 0 };
        let mut encode_fid = |flags| {
            handle[0] = fid::MAX_FID_LEN as u32;
            unsafe {
                sys::name_to_handle_at(
                    libc::AT_FDCWD,
                    path.as_ptr(),
                    handle.as_mut_ptr().cast(),
                    mount_id,
                    flags | follow,
                )
            }
        };
        let mut ret = encode_fid(flags);
        // Kernels before v6.6 reject AT_HANDLE_FID with EINVAL. Drop the
        // flag for the rest of this session and encode a regular handle.
        if ret != 0 && flags != 0 && errno() == EINVAL {
            self.at_handle_fid = 0;
            ret = encode_fid(0);
        }
        if ret != 0 {
            self.error = errno();
        }
        ret
    }

    /// Mount id of `path` relative to `dirfd`. `flags` are `statx` flags,
    /// such as `AT_EMPTY_PATH`. `None` if it cannot be read; `self.error`
    /// is set.
    #[cfg(target_os = "linux")]
    fn mount_id_at(&mut self, dirfd: c_int, path: &CStr, flags: c_int) -> Option<c_int> {
        // `STATX_MNT_ID` and the `stx_mnt_id` offset in `struct statx`.
        // The libc wrapper is absent on musl unless its 1.2.3 cfg is enabled.
        const STATX_MNT_ID: u32 = 0x1000;
        const STX_MNT_ID_OFF: usize = 144;
        let mut buf = [0u8; 256];
        let ret = unsafe {
            libc::syscall(
                libc::SYS_statx as c_long,
                dirfd,
                path.as_ptr(),
                flags,
                STATX_MNT_ID,
                buf.as_mut_ptr(),
            )
        };
        if ret != 0 {
            self.error = errno();
            return None;
        }
        // Kernels before v5.8 do not fill the mount id.
        let mask = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if mask & STATX_MNT_ID == 0 {
            self.error = libc::EOPNOTSUPP;
            return None;
        }
        let id = u64::from_ne_bytes(buf[STX_MNT_ID_OFF..STX_MNT_ID_OFF + 8].try_into().unwrap());
        Some(id as c_int)
    }

    /// Mount id of an open fd. `None` if it cannot be read; `self.error` is set.
    #[cfg(target_os = "linux")]
    fn mount_id_from_fd(&mut self, fd: c_int) -> Option<c_int> {
        self.mount_id_at(fd, &cstring(b""), libc::AT_EMPTY_PATH)
    }

    /// Mount id of `path`. `None` if it cannot be read; `self.error` is set.
    #[cfg(target_os = "linux")]
    fn mount_id_of(&mut self, path: &CStr) -> Option<c_int> {
        self.mount_id_at(libc::AT_FDCWD, path, 0)
    }

    /// Whether the open file `fd` really has the name `path` in `dir`, which
    /// leads to the same file. Mounts can show another file or directory there.
    /// `only_name`: the file has no other hard links.
    pub fn is_name_of(&mut self, fd: c_int, path: &[u8], dir: &[u8], only_name: bool) -> bool {
        #[cfg(target_os = "linux")]
        {
            let error = self.error;
            let mount = self.mount_id_of(&cstring(dir));
            // stdout can come from outside our mount namespace. Then its mount
            // differs, but a file with one name can't be mistaken.
            let same = (mount.is_some() && mount == self.mount_id_from_fd(fd))
                || (only_name && mount == self.mount_id_of(&cstring(path)));
            self.error = error;
            same
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (fd, path, dir, only_name);
            true
        }
    }

    /// Warn for a filesystem or mount watch whose mount id could not be read.
    /// `self.error` is `EOPNOTSUPP` afterwards.
    #[cfg(target_os = "linux")]
    fn warn_mount_id(&mut self, what: &[u8]) {
        if self.scope != WatchScope::Inode {
            let err = if self.error != 0 { self.error } else { libc::EOPNOTSUPP };
            ceprint!("Failed to read mount id of ", what, ": ", strerror(err), "\n");
        }
        self.error = libc::EOPNOTSUPP;
    }

    /// Mount id of `path` when it is on the same mount as filesystem watch
    /// `fswatchid`. `None` if the ids differ (`self.error` cleared) or could
    /// not be read (`self.error` is `EOPNOTSUPP`). A mount id of 0 does not
    /// match.
    #[cfg(target_os = "linux")]
    fn is_same_mount(&mut self, path: &CStr, fswatchid: u64) -> Option<c_int> {
        let new_mntid = match self.mount_id_of(path) {
            Some(id) if id != 0 => id,
            _ => {
                self.warn_mount_id(path.to_bytes());
                return None;
            }
        };
        let dirf = self.watch(fswatchid).dirf;
        let old_name = self.watch(fswatchid).filename.to_bytes().to_vec();
        match self.mount_id_from_fd(dirf) {
            Some(id) if id != 0 && id == new_mntid => {
                self.error = 0;
                Some(id)
            }
            Some(id) if id != 0 => {
                self.error = 0;
                None
            }
            _ => {
                self.warn_mount_id(&old_name);
                None
            }
        }
    }

    /// Whether `mntid` is the mount id of `/`. A mount id of 0 is not.
    #[cfg(target_os = "linux")]
    fn is_root_mount(&mut self, mntid: c_int) -> Option<bool> {
        if mntid == 0 {
            return Some(false);
        }
        let root = self.mount_id_of(&cstring(b"/"))?;
        if root == 0 {
            return Some(false);
        }
        Some(root == mntid)
    }

    /// Build the fid identifying a newly marked file (and register the
    /// filesystem's mount fd).  With `follow`, use the target of a symlink.
    /// Returns (fid, directory O_PATH fd).
    #[cfg(target_os = "linux")]
    fn fanotify_encode_fid(
        &mut self,
        cpath: &CStr,
        dirname: Option<&[u8]>,
        follow: bool,
    ) -> Option<(Vec<u8>, c_int)> {
        let fname = cpath.to_bytes();
        let mut f = vec![0u8; fid::FID_HDR];

        let mut buf: libc::statfs = unsafe { mem::zeroed() };
        if unsafe { libc::statfs(cpath.as_ptr(), &mut buf) } != 0 {
            ceprint!("Statfs failed on ", fname, ": ", strerror(errno()), "\n");
            return None;
        }
        let set_fsid = |f: &mut [u8], buf: &libc::statfs| {
            let fsid: [u8; 8] = unsafe { mem::transmute_copy(&buf.f_fsid) };
            f[4..12].copy_from_slice(&fsid);
            // btrfs fsid.val[1] differs per subvolume. Hash the mount fd by val[0].
            if buf.f_type as u32 as i64 == fid::BTRFS_SUPER_MAGIC {
                fid::clear_fsid_val1(f);
            }
        };
        set_fsid(&mut f, &buf);

        let is_link = self.scope == WatchScope::Inode && {
            use std::os::unix::ffi::OsStrExt;
            let path = std::path::Path::new(std::ffi::OsStr::from_bytes(fname));
            path.symlink_metadata().map_or(false, |m| m.file_type().is_symlink())
        };
        let mut link_fid = is_link && follow;
        if is_link && !follow {
            // The symlink itself can be on another filesystem than its target.
            let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_NOFOLLOW) };
            if fd >= 0 {
                if unsafe { libc::fstatfs(fd, &mut buf) } == 0 {
                    let target = f.clone();
                    set_fsid(&mut f, &buf);
                    link_fid = f != target;
                }
                unsafe { libc::close(fd) };
            }
        }

        // Lookup the filesystem or mount watch by fsid (and null fhandle).
        // It will be used to resolve all events via one mount fd, so reject a watch on
        // another mount of the same filesystem.
        let fswatchid = if self.scope != WatchScope::Inode {
            match self.watch_from_fid(&fid::fsid_key(&f)) {
                Some(fswatchid) => match self.is_same_mount(cpath, fswatchid) {
                    Some(_) => Some(fswatchid),
                    // Mount id could not be read. The warning was already
                    // printed. Keep going without treating id 0 as a match.
                    None if self.error == libc::EOPNOTSUPP => {
                        self.error = 0;
                        None
                    }
                    None if self.error != 0 => {
                        ceprint!(
                            "Failed to compare mounts of ",
                            fname,
                            ": ",
                            strerror(self.error),
                            "\n"
                        );
                        return None;
                    }
                    None => {
                        let other = self.watch(fswatchid).filename.to_bytes().to_vec();
                        let other: &[u8] = if other.is_empty() { b"/" } else { &other };
                        ceprint!(
                            "Failed to watch ",
                            fname,
                            ": ",
                            other,
                            " is another mount of the same filesystem.\n"
                        );
                        self.error = EINVAL;
                        return None;
                    }
                },
                None => None,
            }
        } else if dirname.is_some() {
            // Directory watches record a separate dirfd for every directory.
            self.watch_from_fid(&f)
        } else {
            None
        };
        // Hash filesystem or mount watch by fsid (and null fhandle)
        // with mount_fd as dirfd and a directory path without terminating '/'.
        if let (Some(d), None) = (dirname, fswatchid) {
            let fsidk = fid::fsid_key(&f);
            // A failed mount-id read on a second filesystem watch leaves the
            // existing fsid entry in place.
            if self.watch_from_fid(&fsidk).is_none() {
                let cd = cstring(d);
                let mount_fd = unsafe { libc::open(cd.as_ptr(), libc::O_RDONLY) };
                if mount_fd < 0 {
                    ceprint!("Failed to open ", d, ": ", strerror(errno()), "\n");
                    return None;
                }
                let mntid = match self.mount_id_from_fd(mount_fd) {
                    Some(id) if id != 0 => id,
                    _ => {
                        self.warn_mount_id(d);
                        self.error = 0;
                        0
                    }
                };
                // A subdirectory of the root mount (for example /home) is still
                // the root mount. Store an empty path so a resolved "/" stays in scope.
                // Mount id 0 is not the root mount.
                let on_root = if mntid == 0 {
                    false
                } else {
                    match self.is_root_mount(mntid) {
                        Some(v) => v,
                        None => {
                            self.warn_mount_id(b"/");
                            self.error = 0;
                            false
                        }
                    }
                };
                let stored: &[u8] = if on_root { b"" } else { &d[..d.len() - 1] };
                self.create_watch(0, Some(fsidk), stored, mount_fd);
            }
        }

        let mut handle = [0u32; (8 + fid::MAX_FID_LEN) / 4];
        let mut mount_id: c_int = 0;
        let ret = self.name_to_handle(cpath, &mut handle, &mut mount_id, is_link && follow);
        let hb = handle[0] as usize;
        if ret != 0 || hb > fid::MAX_FID_LEN {
            ceprint!("Encode fid failed on ", fname, ": ", strerror(errno()), "\n");
            return None;
        }
        f.resize(fid::FID_HDR + hb, 0);
        let hbytes: &[u8] =
            unsafe { std::slice::from_raw_parts(handle.as_ptr().cast::<u8>(), 8 + hb) };
        f[fid::HANDLE_OFF..fid::HANDLE_OFF + 8 + hb].copy_from_slice(hbytes);
        fid::set_info_type(
            &mut f,
            if dirname.is_some() {
                fid::FAN_EVENT_INFO_TYPE_DFID
            } else if link_fid {
                fid::SYMLINK
            } else {
                fid::FAN_EVENT_INFO_TYPE_FID
            },
        );
        fid::set_hdr_len(&mut f, (fid::FID_HDR + hb) as u16);

        let mut dirf = 0;
        if let Some(d) = dirname {
            let cd = cstring(d);
            dirf = unsafe { libc::open(cd.as_ptr(), libc::O_PATH) };
            if dirf < 0 {
                ceprint!("Failed to open ", d, ": ", strerror(errno()), "\n");
                return None;
            }
        }
        Some((f, dirf))
    }

    /// Like `filename_from_fid`, for an event of a file that is watched itself:
    /// find its watch by `file`.  `None` if it isn't watched under the directory
    /// and name in `f` anymore.
    #[cfg(target_os = "linux")]
    fn watched_file_path(&mut self, f: &[u8], file: &[u8]) -> Option<*const c_char> {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

        let id = self.watch_from_file(file)?;
        let path = Path::new(OsStr::from_bytes(self.watch(id).filename.to_bytes())).to_owned();
        // It can be a symlink that is watched itself, or one to the file.
        let itself = path.file_name().and_then(|name| {
            let parent = Path::new(".").join(path.parent()?).canonicalize().ok()?;
            Some(parent.join(name))
        });
        // Only look at the target if needed, it can be on a network that is down.
        let target = std::iter::once_with(|| path.canonicalize().ok()).flatten();
        for path in itself.into_iter().chain(target.filter(|p| p.parent().is_some())) {
            let (parent, name) = (path.parent()?, path.file_name()?);
            let full = cstring(path.as_os_str().as_bytes());
            let full = full.to_bytes_with_nul();
            // Printed lines are cut at MAX_STRLEN. Leave room for the rest of the line.
            if full.len() > MAX_STRLEN / 2 {
                continue;
            }
            let end = fid::FID_HDR + fid::handle_bytes(f) as usize;
            if f.get(end..).and_then(|n| n.split(|&c| c == 0).next()) != Some(name.as_bytes()) {
                continue;
            }
            let parent = cstring(parent.as_os_str().as_bytes());
            // Not every filesystem has handles, so try it without a message first.
            let mut handle = [0u32; (8 + fid::MAX_FID_LEN) / 4];
            if self.name_to_handle(&parent, &mut handle, &mut 0, false) != 0 {
                continue;
            }
            let dir = self.fanotify_encode_fid(&parent, None, false);
            // Compare the filesystem and the handle.
            if dir.map_or(false, |(dir, _)| f.get(4..end) == dir.get(4..)) {
                self.fidname[..full.len()].copy_from_slice(full);
                return Some(self.fidname.as_ptr().cast());
            }
        }
        None
    }

    /// Resolve the path of a fid (+ name) into the internal filename
    /// buffer.  `file` is the fid of the file itself, or empty.  `by_file` is
    /// set if only that gave the path.  Returns a pointer to the buffer, or
    /// `None` to fall back to the stored filename.
    #[cfg(target_os = "linux")]
    fn filename_from_fid(
        &mut self,
        f: &[u8],
        file: &[u8],
        by_file: &mut bool,
        is_dir: bool,
    ) -> Option<*const c_char> {
        let mut mount_fd = libc::AT_FDCWD;
        let mut mounted_at_root = false;

        // Match mount_fd from fid->fsid (and null fhandle)
        if let Some(id) = self.watch_from_fid(&fid::fsid_key(f)) {
            mount_fd = self.watch(id).dirf;
            // Empty means the watch is on the root mount
            mounted_at_root = self.watch(id).filename.as_bytes().is_empty();
        }

        let hb = fid::handle_bytes(f) as usize;
        let name_off = fid::FID_HDR + hb;
        let mut name_len: i32 = 0;
        if fid::info_type(f) == fid::FAN_EVENT_INFO_TYPE_DFID_NAME {
            let fid_len = (fid::FID_HDR + hb) as i32;
            name_len = fid::hdr_len(f) as i32 - fid_len;
            if name_len != 0 && f.get(name_off).copied().unwrap_or(0) == 0 {
                name_len = 0; // empty name??
            }
        }

        // Try to get path from file handle. fid is expected to be a directory
        // except for *_SELF events of non-directories.
        let self_nondir_fid = fid::info_type(f) == fid::FAN_EVENT_INFO_TYPE_FID && !is_dir;
        let flags = if self_nondir_fid { libc::O_PATH } else { libc::O_DIRECTORY };
        let mut h = fid::aligned_handle(f);
        let mut dirf = unsafe { sys::open_by_handle_at(mount_fd, h.as_mut_ptr().cast(), flags) };
        if dirf > 0 && mount_fd == libc::AT_FDCWD && self.scope == WatchScope::Inode {
            // The same handle can be another file on another filesystem.
            let mut here: libc::statfs = unsafe { mem::zeroed() };
            if unsafe { libc::fstatfs(dirf, &mut here) } == 0 {
                let fsid: [u8; 8] = unsafe { mem::transmute_copy(&here.f_fsid) };
                // btrfs fsid.val[1] differs per subvolume, and is cleared in `f`.
                let btrfs = here.f_type as u32 as i64 == fid::BTRFS_SUPER_MAGIC;
                let len = if btrfs { 4 } else { 8 };
                if f.get(4..4 + len) != Some(&fsid[..len]) {
                    unsafe { libc::close(dirf) };
                    dirf = -1;
                }
            }
        }
        if dirf > 0 {
            // Got path by handle
        } else if self.scope != WatchScope::Inode {
            // rm -rf delivers events for directories that are already gone.
            let e = errno();
            if e == libc::ESTALE {
                return Some(EMPTY);
            }
            ceprint!("Failed to decode directory fid (", strerror(e), ").\n");
            return None;
        } else if name_len != 0 {
            // For recursive watch look for watch by fid without the name
            let mut key = f.to_vec();
            if key.len() < fid::FID_HDR {
                key.resize(fid::FID_HDR, 0);
            }
            fid::set_info_type(&mut key, fid::FAN_EVENT_INFO_TYPE_DFID);
            fid::set_hdr_len(&mut key, (fid::hdr_len(f) as i32 - name_len) as u16);
            let id = match self.watch_from_fid(&key) {
                Some(v) => v,
                None => {
                    let path = self.watched_file_path(f, file);
                    *by_file = path.is_some();
                    if !*by_file {
                        ceprint!("Failed to lookup path by directory fid.\n");
                    }
                    return path;
                }
            };
            let wdirf = self.watch(id).dirf;
            dirf = if wdirf != 0 { unsafe { libc::dup(wdirf) } } else { -1 };
            if dirf < 0 {
                ceprint!("Failed to get directory fd.\n");
                return None;
            }
        } else {
            // Fallthrough to stored filename
            return None;
        }

        let sym = CString::new(format!("/proc/self/fd/{}", dirf)).unwrap();
        let buf = &mut self.fidname;
        // PATH_MAX - 2 because we have to append two characters to this path,
        // '/' and 0
        let len = unsafe { libc::readlink(sym.as_ptr(), buf.as_mut_ptr().cast(), PATH_MAX - 2) };
        if len < 0 {
            ceprint!("Failed to resolve path from directory fd (", strerror(errno()), ").\n");
            unsafe { libc::close(dirf) };
            return None;
        }
        let mut len = len as usize;
        // if watching a filesystem not mounted on "/" and getting an event in path "/"
        // then the event is from outside the bind mount the filesystem watch was set on.
        if len == 1 && buf[0] == b'/' && !mounted_at_root {
            buf[0] = 0;
            unsafe { libc::close(dirf) };
            if self.scope == WatchScope::Inode {
                // "/", or a mount that doesn't have the directory
                if let Some(path) = self.watched_file_path(f, file) {
                    *by_file = true;
                    return Some(path);
                }
            }
            return Some(self.fidname.as_ptr().cast());
        }
        // Do not append '/' to a non-directory *_SELF path
        if !self_nondir_fid {
            buf[len] = b'/';
            len += 1;
        }
        buf[len] = 0;

        if name_len > 0 {
            // DFID_NAME records already contain the name at the time of the
            // event. The file may have been deleted or moved before we read it.
            let n = (name_len as usize).min(FIDNAME_SIZE - 1 - len);
            for i in 0..n {
                buf[len + i] = f.get(name_off + i).copied().unwrap_or(0);
            }
            buf[len + n] = 0;
        }
        unsafe { libc::close(dirf) };
        Some(buf.as_ptr().cast())
    }

    /// Set up recursive watches on an entire directory tree.
    pub fn watch_recursively(&mut self, path: &[u8], events: i32) -> bool {
        self.watch_recursively_with_exclude(path, events, &HashSet::new())
    }

    /// Set up recursive watches on a directory tree, excluding some
    /// directories (with or without trailing '/').
    pub fn watch_recursively_with_exclude(
        &mut self,
        path: &[u8],
        events: i32,
        exclude_list: &HashSet<Vec<u8>>,
    ) -> bool {
        self.watch_tree(path, events, exclude_list, false)
    }

    /// Like [`Inotifytools::watch_recursively_with_exclude`]. With
    /// `skip_deleted`, the scan skips a missing entry if `readdir()` said it
    /// isn't a directory and the path of its directory still leads there.
    pub fn watch_tree(
        &mut self,
        path: &[u8],
        events: i32,
        exclude_list: &HashSet<Vec<u8>>,
        skip_deleted: bool,
    ) -> bool {
        self.assert_init();

        self.error = 0;
        let cpath = cstring(path);
        let path = cpath.to_bytes();
        let dir = unsafe { libc::opendir(cpath.as_ptr()) };
        if dir.is_null() {
            let e = errno();
            // If not a directory, don't need to do anything special
            if e == ENOTDIR {
                return self.watch_file(path, events);
            }
            self.error = e;
            return false;
        }

        let my_path: Vec<u8> =
            if path.last() != Some(&b'/') { cat!(path, "/") } else { path.to_vec() };

        loop {
            let ent = unsafe { libc::readdir(dir) };
            if ent.is_null() {
                break;
            }
            // Without a known type it could be a directory.
            let is_file = !matches!(unsafe { (*ent).d_type }, libc::DT_DIR | libc::DT_UNKNOWN);
            let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes().to_vec();
            if name != b"." && name != b".." {
                let next_file = cstring(&cat!(my_path, name));
                let mut st: libc::stat = unsafe { mem::zeroed() };
                if unsafe { libc::lstat(next_file.as_ptr(), &mut st) } == -1 {
                    let e = errno();
                    self.error = e;
                    let skip = e == EACCES
                        || (e == ENOENT && skip_deleted && is_file && is_open_dir(&cpath, dir));
                    if !skip {
                        unsafe { libc::closedir(dir) };
                        return false;
                    }
                } else if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                    let next_file = cat!(my_path, name, "/");
                    if !is_excluded(&next_file, exclude_list) {
                        let status =
                            self.watch_tree(&next_file, events, exclude_list, skip_deleted);
                        // For some errors, we will continue.
                        if !status
                            && self.error != EACCES
                            && self.error != ENOENT
                            && self.error != ELOOP
                        {
                            unsafe { libc::closedir(dir) };
                            return false;
                        }
                    }
                }
            }
            self.error = 0;
        }

        unsafe { libc::closedir(dir) };
        self.watch_file(&my_path, events)
    }

    // ----------------------------------------------------------------
    // Reading events
    // ----------------------------------------------------------------

    fn buf(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(self.evbuf.as_ptr().cast::<u8>(), self.evbuf.len() * 4)
        }
    }

    fn buf_mut(&mut self) -> &mut [u8] {
        unsafe {
            std::slice::from_raw_parts_mut(
                self.evbuf.as_mut_ptr().cast::<u8>(),
                self.evbuf.len() * 4,
            )
        }
    }

    pub(crate) fn event_ptr(&mut self) -> *mut sys::inotify_event {
        unsafe { self.evbuf.as_mut_ptr().cast::<u8>().add(self.ret_off).cast() }
    }

    fn rd_u32(&self, off: usize) -> u32 {
        let b = self.buf();
        let g = |i: usize| b.get(off + i).copied().unwrap_or(0);
        u32::from_ne_bytes([g(0), g(1), g(2), g(3)])
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn wr_u32(&mut self, off: usize, v: u32) {
        self.buf_mut()[off..off + 4].copy_from_slice(&v.to_ne_bytes());
    }

    /// The event most recently returned by `next_events`.
    fn current_event(&self) -> Event {
        let o = self.ret_off;
        let len = self.rd_u32(o + 12);
        let name = if len > 0 {
            let b = self.buf();
            let start = (o + EVENT_SIZE).min(b.len());
            let end = (start + len as usize).min(b.len());
            b[start..end].iter().take_while(|&&c| c != 0).copied().collect()
        } else {
            Vec::new()
        };
        Event {
            wd: self.rd_u32(o) as i32,
            mask: self.rd_u32(o + 4),
            cookie: self.rd_u32(o + 8),
            len,
            name,
        }
    }

    /// Get the next event, waiting up to `timeout` seconds (0 or negative:
    /// block).  `None` on timeout or error (see [`Inotifytools::error`]).
    pub fn next_event(&mut self, timeout: c_long) -> Option<Event> {
        let timeout = if timeout == 0 { -1 } else { timeout };
        self.next_events(timeout, 1)
    }

    /// Wait for one event with subsecond precision. None blocks indefinitely,
    /// and a zero duration polls without blocking. See [`Inotifytools::error`]
    /// to distinguish a timeout from an error.
    pub fn next_event_timeout(&mut self, timeout: Option<Duration>) -> Option<Event> {
        self.next_events_raw_timeout(timeout, 1).then(|| self.current_event())
    }

    /// While `on`, return only events that were queued when it was turned on.
    pub fn only_queued(&mut self, on: bool) {
        if !on {
            self.read_limit = None;
        } else if self.read_limit.is_none() {
            let mut bytes: c_uint = 0;
            // For fanotify, the size doesn't include file names.  Only finish what was read.
            if !self.fanotify_mode
                && unsafe { libc::ioctl(self.fd, libc::FIONREAD, &mut bytes) } != 0
            {
                // The next read reports the error.
                return;
            }
            self.read_limit = Some(bytes as usize);
        }
    }

    /// Get the next event, waiting until roughly `num_events` events are
    /// available.  `timeout` in seconds; negative blocks.
    pub fn next_events(&mut self, timeout: c_long, num_events: c_int) -> Option<Event> {
        if self.next_events_raw(timeout, num_events) {
            Some(self.current_event())
        } else {
            None
        }
    }

    /// Advance to the next event; on success it is at `self.ret_off`.
    pub(crate) fn next_events_raw(&mut self, timeout: c_long, num_events: c_int) -> bool {
        let limit = (timeout >= 0).then(|| Duration::from_secs(timeout as u64));
        self.next_events_raw_timeout(limit, num_events)
    }

    fn next_events_raw_timeout(&mut self, timeout: Option<Duration>, num_events: c_int) -> bool {
        self.assert_init();
        niceassert!(
            num_events <= MAX_EVENTS as c_int,
            "num_events <= MAX_EVENTS",
            "too many events requested"
        );

        if num_events < 1 {
            return false;
        }

        let started = Instant::now();
        loop {
            #[allow(unused_mut)]
            let mut event_pid: pid_t = 0;
            self.error = 0;
            self.drop_ignored_watch();
            if let Some(id) = self.event_watch.take() {
                self.destroy_watch(id);
            }

            let mut buffered = false;
            // first_byte is index into event buffer
            if self.first_byte != 0
                && self.first_byte <= self.bytes.wrapping_sub(EVENT_SIZE as isize) as i32
            {
                self.ret_off = self.first_byte as usize;
                let len = self.rd_u32(self.ret_off + 12) as usize;
                if !self.fanotify_mode
                    && self.first_byte as usize + EVENT_SIZE + len > self.bytes as usize
                {
                    // An incomplete event (the kernel never does this).  Move
                    // what we have to the front and read the remainder.
                    let first = self.first_byte as usize;
                    let have = self.bytes as usize - first;
                    self.buf_mut().copy_within(first..first + have, 0);
                    self.bytes = have as isize;
                    self.first_byte = 0;
                } else {
                    self.this_bytes = 0;
                    buffered = true;
                }
            } else if self.first_byte == 0 {
                self.bytes = 0;
            }

            if !buffered {
                if self.read_limit == Some(0) {
                    return false;
                }
                let remaining = match timeout {
                    None | Some(Duration::ZERO) => Duration::ZERO,
                    Some(limit) => match time_left(started, limit) {
                        Some(left) => left,
                        None => return false,
                    },
                };
                let ts = libc::timespec {
                    tv_sec: remaining.as_secs() as _,
                    tv_nsec: remaining.subsec_nanos() as _,
                };
                let mut pfd = libc::pollfd { fd: self.fd, events: libc::POLLIN, revents: 0 };
                let tsp =
                    if timeout.is_none() { ptr::null() } else { &ts as *const libc::timespec };
                let rc = unsafe { libc::ppoll(&mut pfd, 1, tsp, ptr::null()) };
                if rc <= 0 {
                    // Leave error at zero for a timeout.
                    if rc < 0 {
                        self.error = errno();
                    }
                    return false;
                }

                // Wait until we have enough bytes to read. The descriptor is
                // already readable, so polling it again would return at once.
                // Pause between size checks, retaining the original deadline
                // and leaving a partial batch queued if the timeout expires.
                let mut bytes_to_read: c_uint = 0;
                let mut rc;
                loop {
                    rc = unsafe { libc::ioctl(self.fd, libc::FIONREAD, &mut bytes_to_read) };
                    if rc != 0 || bytes_to_read as usize >= EVENT_SIZE * num_events as usize {
                        break;
                    }
                    let mut pause = Duration::from_millis(10);
                    if let Some(limit) = timeout {
                        match time_left(started, limit) {
                            Some(left) => pause = pause.min(left),
                            None => return false,
                        }
                    }
                    let ts = libc::timespec { tv_sec: 0, tv_nsec: pause.as_nanos() as _ };
                    if unsafe { libc::ppoll(ptr::null_mut(), 0, &ts, ptr::null()) } < 0 {
                        self.error = errno();
                        return false;
                    }
                    // A pause can overrun under load. Leave even a newly full
                    // batch queued if the original deadline has expired.
                    if timeout.map_or(false, |limit| time_left(started, limit).is_none()) {
                        return false;
                    }
                }
                if rc == -1 {
                    self.error = errno();
                    return false;
                }

                let cap = EVENT_SIZE * MAX_EVENTS;
                let off = (self.bytes.max(0) as usize).min(cap);
                let size = self.read_limit.map_or(cap - off, |limit| limit.min(cap - off));
                let n = unsafe {
                    libc::read(self.fd, self.evbuf.as_mut_ptr().cast::<u8>().add(off).cast(), size)
                };
                if n < 0 {
                    self.error = errno();
                    return false;
                }
                if n == 0 {
                    ceprint!(
                        "Inotify reported end-of-file.  Possibly too many events occurred at once.\n"
                    );
                    return false;
                }
                self.this_bytes = n as isize;
                self.read_limit = self.read_limit.map(|limit| limit - n as usize);
            }

            // more_events:
            self.ret_off = self.first_byte as usize;
            self.count_wd = None;
            if self.fanotify_mode {
                #[cfg(target_os = "linux")]
                if !self.convert_fanotify_event(&mut event_pid) {
                    return false;
                }
            } else {
                let len = self.rd_u32(self.ret_off + 12) as i32;
                self.first_byte += EVENT_SIZE as i32 + len;
                if self.rd_u32(self.ret_off + 4) & IN_IGNORED as u32 != 0 {
                    // Keep the name available while the caller handles the event.
                    let wd = self.rd_u32(self.ret_off) as i32;
                    for id in self.watches_from_wd(wd) {
                        self.watches.get_mut(&id).unwrap().dropped = true;
                    }
                    self.ignored_wd = Some(wd);
                }
            }

            self.bytes += self.this_bytes;
            niceassert!(
                self.first_byte as isize <= self.bytes,
                "first_byte <= bytes",
                "ridiculously long filename, things will almost certainly screw up."
            );
            if self.first_byte as isize == self.bytes {
                self.first_byte = 0;
            }

            // Skip events from self due to open_by_handle_at()
            if self.self_pid != 0 && self.self_pid == event_pid {
                continue;
            }

            // Skip a mount or filesystem event whose path could not be resolved.
            if self.scope != WatchScope::Inode && self.rd_u32(self.ret_off) == 0 {
                continue;
            }

            if self.rd_u32(self.ret_off + 4) & IN_MOVE_SELF as u32 != 0 {
                self.moved_itself(self.rd_u32(self.ret_off) as i32);
            }

            if self.regex.is_some() {
                let mask = self.rd_u32(self.ret_off + 4) as i32;
                // Keep new directories available for recursive watch bookkeeping.
                let keep_for_recursion = self.recursive_watch != 0 && is_new_directory_event(mask);
                if !keep_for_recursion {
                    let ev = self.current_event();
                    if !self.event_matches_filter(&ev) {
                        let moved_dir = mask & IN_MOVE != 0 && mask & IN_ISDIR != 0;
                        if moved_dir || mask & IN_Q_OVERFLOW != 0 {
                            // The caller won't know that it may have missed a rename.
                            self.filenames_unsure();
                        }
                        continue;
                    }
                }
            }

            if self.collect_stats {
                let (wd, mask) = (self.rd_u32(self.ret_off) as i32, self.rd_u32(self.ret_off + 4));
                self.record_stats(self.count_wd.unwrap_or(wd), mask);
            }

            return true;
        }
    }

    /// Convert the fanotify event at `ret_off` into an inotify event in the
    /// second half of the event buffer.
    #[cfg(target_os = "linux")]
    fn convert_fanotify_event(&mut self, event_pid: &mut pid_t) -> bool {
        let meta = self.ret_off;
        let info = meta + fid::META_LEN;
        let event_len = self.rd_u32(meta);

        self.first_byte = self.first_byte.wrapping_add(event_len as i32);
        *event_pid = self.rd_u32(meta + 20) as pid_t;

        let mut fid_off: Option<usize> = None;
        let mut name_off: Option<usize> = None;
        let mut fid_len: i32 = 0;
        let mut name_len: i32 = 0;
        if event_len as usize > fid::META_LEN {
            let b = self.buf();
            let t = b.get(info).copied().unwrap_or(0);
            if t == fid::FAN_EVENT_INFO_TYPE_FID
                || t == fid::FAN_EVENT_INFO_TYPE_DFID
                || t == fid::FAN_EVENT_INFO_TYPE_DFID_NAME
            {
                let rec = &b[info.min(b.len())..];
                fid_off = Some(info);
                let hb = fid::handle_bytes(rec) as usize;
                fid_len = (fid::FID_HDR + hb) as i32;
                if t == fid::FAN_EVENT_INFO_TYPE_DFID_NAME {
                    name_len = fid::hdr_len(rec) as i32 - fid_len;
                }
                if name_len > 0 {
                    name_off = Some(info + fid::FID_HDR + hb);
                }
                // Convert zero padding to zero name_len.  For some events on
                // directories, the fid is that of the dir and name is ".".  Do
                // not include "." name in fid hash, but keep it for debug print.
                let n0 = name_off.and_then(|o| b.get(o).copied()).unwrap_or(0);
                let n1 = name_off.and_then(|o| b.get(o + 1).copied()).unwrap_or(0);
                if name_len != 0 && (n0 == 0 || (n0 == b'.' && n1 == 0)) {
                    let newlen = (fid::hdr_len(rec) as i32 - name_len) as u16;
                    let bm = self.buf_mut();
                    bm[info + 2..info + 4].copy_from_slice(&newlen.to_ne_bytes());
                    name_len = 0;
                }
            }
        }
        let fid_off = match fid_off {
            Some(v) => v,
            None => {
                ceprint!("No fid in fanotify event.\n");
                return false;
            }
        };
        let name: Vec<u8> = match name_off {
            Some(o) => self.buf()[o.min(self.buf().len())..]
                .iter()
                .take_while(|&&c| c != 0)
                .copied()
                .collect(),
            None => Vec::new(),
        };
        if self.verbosity > 1 {
            ceprint!(
                "fanotify_event: bytes=",
                self.bytes,
                ", first_byte=",
                self.first_byte,
                ", this_bytes=",
                self.this_bytes,
                ", event_len=",
                event_len,
                ", fid_len=",
                fid_len,
                ", name_len=",
                name_len,
                ", name=",
                name,
                "\n"
            );
        }

        self.ret_off = MAX_EVENTS * EVENT_SIZE;
        // btrfs fsid.val[1] differs per subvolume. Hash the event by val[0].
        {
            let b = self.buf_mut();
            let rec = &mut b[fid_off..];
            if fid::handle_type(rec) == fid::FILEID_BTRFS_WITHOUT_PARENT {
                fid::clear_fsid_val1(rec);
            }
        }
        let fid_bytes: Vec<u8> = {
            let b = self.buf();
            let hl = fid::hdr_len(&b[fid_off..]) as usize;
            b[fid_off..(fid_off + hl).min(MAX_EVENTS * EVENT_SIZE)].to_vec()
        };
        let mut wd = self.watch_from_fid(&fid_bytes).map(|id| self.watch(id).wd);
        let mask = u64::from_ne_bytes(self.buf()[meta + 8..meta + 16].try_into().unwrap());
        if wd.is_none() {
            let is_dir = mask as u32 & IN_ISDIR as u32 != 0;
            // After its directory and name, an event can have the file itself.
            let end = (meta + event_len as usize).min(MAX_EVENTS * EVENT_SIZE);
            let mut file = self.buf().get(fid_off + fid_bytes.len()..end).unwrap_or(&[]).to_vec();
            if fid::handle_type(&file) == fid::FILEID_BTRFS_WITHOUT_PARENT {
                fid::clear_fsid_val1(&mut file);
            }
            let mut by_file = false;
            let filename = self
                .filename_from_fid(&fid_bytes, &file, &mut by_file, is_dir)
                .map(|p| unsafe { CStr::from_ptr(p) }.to_bytes().to_vec());
            let mut empty_path = false;
            if let Some(f) = filename.as_ref() {
                if !f.is_empty() {
                    // The directory can be renamed later, so check it each time.
                    let key = if by_file { None } else { Some(fid_bytes.clone()) };
                    match self.create_watch(0, key, f, 0) {
                        Some(w) => wd = Some(w),
                        None => return false,
                    }
                    if by_file {
                        self.event_watch = wd.and_then(|w| self.watch_from_wd(w));
                    }
                } else {
                    empty_path = true;
                }
            }

            // Count events of a watched file, whether its path was found or not. The path
            // can be the one of another watch by now.
            // An event like MOVE_SELF only has the file.
            if by_file || wd.is_none() {
                let file = if file.is_empty() { &fid_bytes } else { &file };
                self.count_wd = self.watch_from_file(file).map(|id| self.watch(id).wd);
            }

            // An empty path is a skipped event, so it stays quiet. Our own events
            // are skipped too, but later events can need the path stored above.
            if self.verbosity != 0 && !empty_path && *event_pid != self.self_pid {
                let b = self.buf();
                let mut idb = [0u8; mem::size_of::<libc::c_ulong>()];
                for (i, x) in idb.iter_mut().enumerate() {
                    *x = b.get(fid_off + fid::FID_HDR + i).copied().unwrap_or(0);
                }
                let id = libc::c_ulong::from_ne_bytes(idb);
                let rec = &b[fid_off..];
                ceprint!(
                    format!(
                        "[fid={:x}.{:x}.{:x};name='",
                        fid::fsid_val(rec, 0),
                        fid::fsid_val(rec, 1),
                        id
                    ),
                    name,
                    "'] ",
                    filename.as_deref().unwrap_or(b"(path could not be resolved)"),
                    "\n"
                );
            }
        }

        let ret = self.ret_off;
        self.wr_u32(ret, wd.unwrap_or(0) as u32);
        self.wr_u32(ret + 4, mask as u32);
        self.wr_u32(ret + 12, name_len as u32);
        if name_len > 0 {
            let src = name_off.unwrap();
            let n = (name_len as usize).min(MAX_EVENTS * EVENT_SIZE - EVENT_SIZE);
            let b = self.buf_mut();
            for i in 0..n {
                b[ret + EVENT_SIZE + i] =
                    if src + i < MAX_EVENTS * EVENT_SIZE { b[src + i] } else { 0 };
            }
        }
        true
    }

    // ----------------------------------------------------------------
    // Regular expression filtering
    // ----------------------------------------------------------------

    fn do_ignore_events_by_regex(
        &mut self,
        pattern: Option<&[u8]>,
        flags: c_int,
        invert: bool,
        recursive: c_int,
    ) -> bool {
        let pattern = match pattern {
            Some(v) => v,
            None => {
                self.regex = None;
                return true;
            }
        };

        self.regex = None;
        self.invert_regexp = invert;
        self.recursive_watch = recursive;

        let mut re: Box<sys::regex_t> = Box::new(sys::regex_t::zeroed());
        let cpat = cstring(pattern);
        let ret = unsafe { sys::regcomp(&mut *re, cpat.as_ptr(), flags | sys::REG_NOSUB) };
        if ret == 0 {
            self.regex = Some(Regex(re));
            return true;
        }

        self.error = EINVAL;
        false
    }

    /// Ignore events on files whose path matches the POSIX regular
    /// expression `pattern` (compiled with `flags`, e.g. `REG_EXTENDED`).
    /// `None` removes the filter.  With `recursive`, directory
    /// creation/move-in events are never filtered.
    pub fn ignore_events_by_regex(
        &mut self,
        pattern: Option<&[u8]>,
        flags: c_int,
        recursive: c_int,
    ) -> bool {
        self.do_ignore_events_by_regex(pattern, flags, false, recursive)
    }

    /// Ignore events on files whose path does NOT match `pattern`.
    pub fn ignore_events_by_inverted_regex(
        &mut self,
        pattern: Option<&[u8]>,
        flags: c_int,
        recursive: c_int,
    ) -> bool {
        self.do_ignore_events_by_regex(pattern, flags, true, recursive)
    }

    /// Test the event path against the installed filter, without the exception
    /// for directory events needed to maintain recursive watches.
    pub fn event_matches_filter(&mut self, event: &Event) -> bool {
        if self.regex.is_none() {
            return true;
        }
        let mut match_name = NString::new();
        self.snprintf(&mut match_name, MAX_STRLEN as c_int, event, Some(b"%w%f"));
        let path = cstring(match_name.as_bytes());
        let re = self.regex.as_ref().unwrap();
        let matched = unsafe { sys::regexec(&*re.0, path.as_ptr(), 0, ptr::null_mut(), 0) } == 0;
        matched == self.invert_regexp
    }

    // ----------------------------------------------------------------
    // Formatting
    // ----------------------------------------------------------------

    /// Convert an event mask to a `sep`-separated string, in the internal
    /// buffer (as the C API returns it).
    pub(crate) fn event_to_str_sep_ptr(&mut self, events: c_int, sep: u8) -> *mut c_char {
        const NAMES: [(i32, &[u8]); 18] = [
            (IN_ACCESS, b"ACCESS"),
            (IN_MODIFY, b"MODIFY"),
            (IN_ATTRIB, b"ATTRIB"),
            (IN_CLOSE_WRITE, b"CLOSE_WRITE"),
            (IN_CLOSE_NOWRITE, b"CLOSE_NOWRITE"),
            (IN_OPEN, b"OPEN"),
            (IN_MOVED_FROM, b"MOVED_FROM"),
            (IN_MOVED_TO, b"MOVED_TO"),
            (IN_CREATE, b"CREATE"),
            (IN_DELETE, b"DELETE"),
            (IN_DELETE_SELF, b"DELETE_SELF"),
            (IN_UNMOUNT, b"UNMOUNT"),
            (IN_Q_OVERFLOW, b"Q_OVERFLOW"),
            (IN_IGNORED, b"IGNORED"),
            (IN_CLOSE, b"CLOSE"),
            (IN_MOVE_SELF, b"MOVE_SELF"),
            (IN_ISDIR, b"ISDIR"),
            (IN_ONESHOT, b"ONESHOT"),
        ];
        let ret = &mut *self.evstr;
        let strlen = |r: &[u8]| r.iter().position(|&c| c == 0).unwrap_or(r.len());
        ret[0] = 0;
        ret[1] = 0;
        for (flag, name) in NAMES {
            if flag & events != 0 {
                // charcat(ret, sep); strncat(ret, name, ...);
                let l = strlen(&ret[..]);
                ret[l] = sep;
                ret[l + 1] = 0;
                let l = strlen(&ret[..]);
                ret[l..l + name.len()].copy_from_slice(name);
                ret[l + name.len()] = 0;
            }
        }

        // Maybe we didn't match any... ?
        if ret[0] == 0 {
            let s = format!("0x{:08x}", events as u32);
            ret[0] = sep;
            ret[1..1 + s.len()].copy_from_slice(s.as_bytes());
            ret[1 + s.len()] = 0;
        }

        unsafe { ret.as_mut_ptr().add(1).cast() }
    }

    /// Convert an event mask to a string of event names separated by `sep`.
    /// Unknown masks are rendered in hexadecimal.
    pub fn event_to_str_sep(&mut self, events: c_int, sep: u8) -> Vec<u8> {
        let p = self.event_to_str_sep_ptr(events, sep);
        unsafe { CStr::from_ptr(p) }.to_bytes().to_vec()
    }

    /// Convert an event mask to a comma-separated string of event names.
    pub fn event_to_str(&mut self, events: c_int) -> Vec<u8> {
        self.event_to_str_sep(events, b',')
    }

    /// Set the strftime format used for `%T`.
    pub fn set_printf_timefmt(&mut self, fmt: &[u8]) {
        self.timefmt = Some(cstring(fmt).into_bytes());
    }

    /// Stop substituting `%T`.
    pub fn clear_timefmt(&mut self) {
        self.timefmt = None;
    }

    /// Construct a string from an event using a printf-like format (`%w`,
    /// `%f`, `%e`, `%Xe`, `%c`, `%T`, `%0`, `%n`, `%%`), writing at most
    /// `size` characters.  Returns the number of characters written minus
    /// one, or -1 on error (C API compatible).
    pub fn snprintf(
        &mut self,
        out: &mut NString,
        size: c_int,
        ev: &Event,
        fmt: Option<&[u8]>,
    ) -> c_int {
        let path = self.filename_from_event(ev);
        let filename = &path.filename;
        let dirnamelen = path.dirnamelen;
        let eventname = &path.eventname;

        let fmt = match fmt {
            Some(f) if !f.is_empty() => f,
            _ => {
                self.error = EINVAL;
                return -1;
            }
        };
        if fmt.len() > MAX_STRLEN || size > MAX_STRLEN as c_int {
            self.error = EMSGSIZE;
            return -1;
        }

        let size = size as i64;
        let flen = fmt.len();
        let mut ind: u32 = 0;
        let mut i: usize = 0;
        while i < flen && (ind as i64) < size - 1 {
            if fmt[i] != b'%' {
                out.buf[ind as usize] = fmt[i];
                ind += 1;
                i += 1;
                continue;
            }

            if i == flen - 1 {
                // last character is %, invalid
                self.error = EINVAL;
                return ind as c_int;
            }

            let ch1 = fmt[i + 1];
            let room = (size - ind as i64) as usize;

            match ch1 {
                b'%' | b'0' | b'n' => {
                    out.buf[ind as usize] = match ch1 {
                        b'%' => b'%',
                        b'0' => 0,
                        _ => b'\n',
                    };
                    ind += 1;
                }
                b'w' => {
                    if dirnamelen <= room {
                        strncpy(&mut out.buf, ind, filename, dirnamelen);
                        ind += dirnamelen as u32;
                    }
                }
                b'f' => {
                    strncpy(&mut out.buf, ind, eventname, room);
                    ind += eventname.len() as u32;
                }
                b'c' => {
                    let s = format!("{:x}", ev.cookie);
                    // snprintf(&buf[ind], room, "%x", cookie)
                    let n = s.len().min(room - 1);
                    let start = ind as usize;
                    out.buf[start..start + n].copy_from_slice(&s.as_bytes()[..n]);
                    out.buf[start + n] = 0;
                    ind += s.len() as u32;
                }
                b'e' => {
                    let s = self.event_to_str_sep(ev.mask as c_int, b',');
                    strncpy(&mut out.buf, ind, &s, room);
                    ind += s.len() as u32;
                }
                b'T' => {
                    let timestr = if let Some(tf) = &self.timefmt {
                        match strftime_now(tf) {
                            Some(t) => t,
                            None => {
                                // time format probably invalid
                                self.error = EINVAL;
                                return ind as c_int;
                            }
                        }
                    } else {
                        Vec::new()
                    };
                    strncpy(&mut out.buf, ind, &timestr, room);
                    ind += timestr.len() as u32;
                }
                _ => {
                    // Check if next char in fmt is e
                    if i < flen - 2 && fmt[i + 2] == b'e' {
                        let s = self.event_to_str_sep(ev.mask as c_int, ch1);
                        strncpy(&mut out.buf, ind, &s, room);
                        ind += s.len() as u32;
                        i += 3;
                        continue;
                    }

                    // OK, this wasn't a special format character, just
                    // output it as normal
                    if (ind as usize) < MAX_STRLEN {
                        out.buf[ind as usize] = b'%';
                        ind += 1;
                    }
                    if (ind as usize) < MAX_STRLEN {
                        out.buf[ind as usize] = ch1;
                        ind += 1;
                    }
                }
            }
            i += 2;
        }
        out.len = ind;

        ind.wrapping_sub(1) as c_int
    }

    /// Like [`Inotifytools::snprintf`] with `size` = `MAX_STRLEN`.
    pub fn sprintf(&mut self, out: &mut NString, ev: &Event, fmt: Option<&[u8]>) -> c_int {
        self.snprintf(out, MAX_STRLEN as c_int, ev, fmt)
    }

    /// Format an event and write it to a C stream.
    ///
    /// # Safety
    /// `file` must be NULL or a valid, open C `FILE` stream.
    pub unsafe fn fprintf_to(
        &mut self,
        file: *mut libc::FILE,
        ev: &Event,
        fmt: Option<&[u8]>,
    ) -> c_int {
        let mut out = self.print_out.take().unwrap_or_else(NString::new);
        let ret = self.sprintf(&mut out, ev, fmt);
        if ret != -1 {
            crate::cio::write_to(file, out.as_bytes());
        }
        self.print_out = Some(out);
        ret
    }

    /// Format an event and write it to (C) standard output.
    pub fn printf(&mut self, ev: &Event, fmt: Option<&[u8]>) -> c_int {
        unsafe { self.fprintf_to(crate::cio::c_stdout(), ev, fmt) }
    }

    // ----------------------------------------------------------------
    // Statistics
    // ----------------------------------------------------------------

    fn record_stats(&mut self, wd: i32, mask: u32) {
        let id = match self.watch_from_wd(wd) {
            Some(v) => v,
            None => {
                return;
            }
        };
        if let Some(w) = self.watches.get_mut(&id) {
            w.stats.record(mask);
        }
        self.totals.record(mask);
    }

    /// Initialise or reset statistics collection.
    pub fn initialize_stats(&mut self) {
        self.assert_init();

        // if already collecting stats, reset stats
        if self.collect_stats {
            let ids: Vec<u64> = self.by_wd.values().copied().collect();
            for id in ids {
                if let Some(w) = self.watches.get_mut(&id) {
                    w.stats = WatchStats::default();
                }
            }
        }
        self.totals = WatchStats::default();
        self.collect_stats = true;
    }

    /// Number of occurrences of `event` (0 for total) on watch `wd`, or -1.
    pub fn get_stat_by_wd(&self, wd: i32, event: c_int) -> c_int {
        if !self.collect_stats {
            return -1;
        }
        let id = match self.real_watch_from_wd(wd) {
            Some(v) => v,
            None => {
                return -1;
            }
        };
        match self.watch(id).stats.get(event) {
            Some(v) => v as c_int,
            None => -1,
        }
    }

    /// Number of occurrences of `event` (0 for total) over all watches, or
    /// -1.
    pub fn get_stat_total(&self, event: c_int) -> c_int {
        if !self.collect_stats {
            return -1;
        }
        match self.totals.get(event) {
            Some(v) => v as c_int,
            None => -1,
        }
    }

    /// Number of occurrences of `event` on the watch for `filename`, or -1.
    pub fn get_stat_by_filename(&self, filename: &[u8], event: c_int) -> c_int {
        self.get_stat_by_wd(self.wd_from_filename(filename), event)
    }

    /// All watches (by watch descriptor) with their statistics, sorted by
    /// an event's count: `sort_event` > 0 ascending by that event, 0
    /// ascending by total, -1 descending by total, other negative values
    /// descending by `-sort_event`.  Ties are broken by watch descriptor.
    /// Use [`Inotifytools::filename_from_watch`] to get a watch's filename.
    pub fn watches_sorted_by_event(&self, sort_event: c_int) -> Vec<(WatchRef, WatchStats)> {
        let (event, asc) = if sort_event == -1 {
            (0, false)
        } else if sort_event < 0 {
            (sort_event.wrapping_neg(), false)
        } else {
            (sort_event, true)
        };
        let watches = self.by_wd.values().copied();
        let mut ids: Vec<u64> = watches.filter(|&id| Some(id) != self.event_watch).collect();
        ids.sort_by(|a, b| {
            let (wa, wb) = (self.watch(*a), self.watch(*b));
            let i1 = wa.stats.get(event).unwrap_or(0);
            let i2 = wb.stats.get(event).unwrap_or(0);
            if i1 == i2 {
                wa.wd.cmp(&wb.wd)
            } else if asc {
                i1.cmp(&i2)
            } else {
                i2.cmp(&i1)
            }
        });
        ids.into_iter().map(|id| (WatchRef(id), self.watch(id).stats)).collect()
    }

    /// The filename of a watch (resolving fanotify filesystem watch fids),
    /// or empty if the watch no longer exists.
    pub fn filename_from_watch(&mut self, w: WatchRef) -> Vec<u8> {
        if !self.watches.contains_key(&w.0) {
            return Vec::new();
        }
        let p = self.filename_from_watch_id(w.0);
        unsafe { CStr::from_ptr(p) }.to_bytes().to_vec()
    }

    // ----------------------------------------------------------------
    // Kernel limits
    // ----------------------------------------------------------------

    fn read_num_from_file(&mut self, path: &[u8]) -> Option<c_int> {
        unsafe {
            let f = libc::fopen(path.as_ptr().cast(), b"r\0".as_ptr().cast());
            if f.is_null() {
                self.error = errno();
                return None;
            }
            let mut num: c_int = 0;
            if libc::fscanf(f, b"%d\0".as_ptr().cast(), &mut num as *mut c_int) == libc::EOF {
                self.error = errno();
                let fclose_ret = libc::fclose(f);
                niceassert!(fclose_ret == 0, "!fclose_ret", "");
                return None;
            }
            let fclose_ret = libc::fclose(f);
            niceassert!(fclose_ret == 0, "!fclose_ret", "");
            Some(num)
        }
    }

    /// The maximum number of events queued in the kernel, or -1.
    pub fn get_max_queued_events(&mut self) -> c_int {
        self.read_num_from_file(QUEUE_SIZE_PATH).unwrap_or(-1)
    }

    /// The maximum number of inotify instances per user, or -1.
    pub fn get_max_user_instances(&mut self) -> c_int {
        self.read_num_from_file(INSTANCES_PATH).unwrap_or(-1)
    }

    /// The maximum number of inotify watches per user, or -1.
    pub fn get_max_user_watches(&mut self) -> c_int {
        self.read_num_from_file(WATCHES_SIZE_PATH).unwrap_or(-1)
    }
}

/// Time left of a positive `timeout` that began at `started`, or
/// `None` once it has run out.
fn time_left(started: Instant, timeout: Duration) -> Option<Duration> {
    timeout.checked_sub(started.elapsed()).filter(|left| !left.is_zero())
}

/// `strncpy(&buf[ind], src, n)`: copy `src` and zero-fill up to `n` bytes.
fn strncpy(buf: &mut [u8; MAX_STRLEN], ind: u32, src: &[u8], n: usize) {
    let start = ind as usize;
    if start >= MAX_STRLEN {
        return;
    }
    let end = start.saturating_add(n).min(MAX_STRLEN);
    for (k, slot) in buf[start..end].iter_mut().enumerate() {
        *slot = src.get(k).copied().unwrap_or(0);
    }
}

/// `strftime()` of the current local time; `None` if the result is empty
/// (which the original treats as an invalid format).
fn strftime_now(fmt: &[u8]) -> Option<Vec<u8>> {
    let cfmt = cstring(fmt);
    let mut buf = vec![0u8; MAX_STRLEN];
    unsafe {
        let now = libc::time(ptr::null_mut());
        let mut tm: libc::tm = mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let n = libc::strftime(buf.as_mut_ptr().cast(), MAX_STRLEN - 1, cfmt.as_ptr(), &tm);
        if n == 0 {
            return None;
        }
        buf.truncate(n);
    }
    Some(buf)
}

/// Whether the directory `next_file` ("dir/") is in `exclude_list` (with or
/// without trailing '/').
pub fn is_excluded(next_file: &[u8], exclude_list: &HashSet<Vec<u8>>) -> bool {
    let name = next_file.strip_suffix(b"/").unwrap_or(next_file);
    exclude_list.contains(name) || exclude_list.contains(next_file)
}

/// Device and inode of the file at `path`, or of its target if `follow` is set.
pub fn file_id(path: &[u8], follow: bool) -> Option<(u64, u64)> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let path = std::ffi::OsStr::from_bytes(path);
    let meta = if follow { std::fs::metadata(path) } else { std::fs::symlink_metadata(path) };
    meta.ok().map(|m| (m.dev(), m.ino()))
}

/// Whether `path` is a directory (not following symlinks).  Prints a
/// diagnostic for errors other than `ENOENT`.
pub fn isdir(path: &[u8]) -> bool {
    let cpath = cstring(path);
    let mut st: libc::stat = unsafe { mem::zeroed() };
    if unsafe { libc::lstat(cpath.as_ptr(), &mut st) } == -1 {
        let e = errno();
        if e != ENOENT {
            ceprint!("Stat failed on ", cpath, ": ", strerror(e), "\n");
        }
        return false;
    }
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// Whether `path` still leads to the open directory `dir`.
// Inlined, its buffers would grow every stack frame of the recursive scan.
#[inline(never)]
fn is_open_dir(path: &CStr, dir: *mut libc::DIR) -> bool {
    let mut st: [libc::stat; 2] = unsafe { mem::zeroed() };
    let ok = unsafe {
        libc::stat(path.as_ptr(), &mut st[0]) == 0 && libc::fstat(libc::dirfd(dir), &mut st[1]) == 0
    };
    ok && st[1].st_nlink > 0 && st[0].st_dev == st[1].st_dev && st[0].st_ino == st[1].st_ino
}

/// Convert a single event name (case insensitive, without `IN_`) to its
/// mask; 0 for empty, -1 for unknown.
fn onestr_to_event(event: &[u8]) -> c_int {
    if event.is_empty() {
        return 0;
    }
    const TABLE: [(&[u8], i32); 20] = [
        (b"ACCESS", IN_ACCESS),
        (b"MODIFY", IN_MODIFY),
        (b"ATTRIB", IN_ATTRIB),
        (b"CLOSE_WRITE", IN_CLOSE_WRITE),
        (b"CLOSE_NOWRITE", IN_CLOSE_NOWRITE),
        (b"OPEN", IN_OPEN),
        (b"MOVED_FROM", IN_MOVED_FROM),
        (b"MOVED_TO", IN_MOVED_TO),
        (b"CREATE", IN_CREATE),
        (b"DELETE", IN_DELETE),
        (b"DELETE_SELF", IN_DELETE_SELF),
        (b"UNMOUNT", IN_UNMOUNT),
        (b"Q_OVERFLOW", IN_Q_OVERFLOW),
        (b"IGNORED", IN_IGNORED),
        (b"CLOSE", IN_CLOSE),
        (b"MOVE_SELF", IN_MOVE_SELF),
        (b"MOVE", IN_MOVE),
        (b"ISDIR", IN_ISDIR),
        (b"ONESHOT", IN_ONESHOT),
        (b"ALL_EVENTS", IN_ALL_EVENTS),
    ];
    TABLE.iter().find(|(name, _)| name.eq_ignore_ascii_case(event)).map(|&(_, v)| v).unwrap_or(-1)
}

/// Convert `sep`-separated event names to a mask.  Returns 0 if `event` is
/// empty or contains an empty element, -1 if an element is unknown or `sep`
/// is a letter, '_' or NUL.
pub fn str_to_event_sep(event: Option<&[u8]>, sep: u8) -> c_int {
    if sep == 0 || sep == b'_' || sep.is_ascii_alphabetic() {
        return -1;
    }

    const EVENTSTR_SIZE: usize = 4096;
    let event = match event {
        Some(v) => v,
        None => return 0,
    };
    // Treat the input as a C string.
    let event = &event[..event.iter().position(|&c| c == 0).unwrap_or(event.len())];
    if event.is_empty() {
        return 0;
    }

    let find = |s: &[u8]| s.iter().position(|&c| c == sep);
    let mut ret: c_int = 0;
    let mut event1: &[u8] = event;
    let mut event2 = find(event1);
    while !event1.is_empty() {
        let mut len = match event2 {
            Some(p) => {
                niceassert!(
                    p < EVENTSTR_SIZE,
                    "len < eventstr_size",
                    "malformed event string (very long)"
                );
                p
            }
            None => event1.len(),
        };
        if len > EVENTSTR_SIZE - 1 {
            len = EVENTSTR_SIZE - 1;
        }

        let ret1 = onestr_to_event(&event1[..len]);
        if ret1 == 0 || ret1 == -1 {
            ret = ret1;
            break;
        }
        ret |= ret1;

        match event2 {
            None => break,
            Some(p) => {
                // jump over 'sep' character
                event1 = &event1[p + 1..];
                // if last character was 'sep'...
                if event1.is_empty() {
                    return 0;
                }
                event2 = find(event1);
            }
        }
    }

    ret
}

/// Convert comma-separated event names to a mask; see [`str_to_event_sep`].
pub fn str_to_event(event: Option<&[u8]>) -> c_int {
    str_to_event_sep(event, b',')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn str_to_event_matches_c_semantics() {
        let e = |s: &str| str_to_event(Some(s.as_bytes()));
        assert_eq!(e("open,modify,access"), IN_OPEN | IN_MODIFY | IN_ACCESS);
        assert_eq!(e(",open,modify,access"), 0);
        assert_eq!(e("open,modify,access,"), 0);
        assert_eq!(e("open,modify,,access,close"), 0);
        assert_eq!(e("open,mod,access,close"), -1);
        assert_eq!(e("CLOSE"), IN_CLOSE);
        assert_eq!(e(""), 0);
        assert_eq!(str_to_event(None), 0);
        assert_eq!(str_to_event_sep(Some(b"open:modify"), b':'), IN_OPEN | IN_MODIFY);
        assert_eq!(str_to_event_sep(Some(b"open:modify"), b'o'), -1);
        assert_eq!(str_to_event_sep(Some(b"open:modify"), 0), -1);
    }

    #[test]
    fn event_to_str_order_and_unknown() {
        let mut lib = Inotifytools::new();
        assert_eq!(lib.event_to_str(IN_OPEN | IN_MODIFY | IN_ACCESS), b"ACCESS,MODIFY,OPEN");
        assert_eq!(lib.event_to_str_sep(IN_CLOSE_WRITE, b'.'), b"CLOSE_WRITE.CLOSE");
        assert_eq!(lib.event_to_str(0x1000), b"0x00001000");
        assert_eq!(lib.event_to_str(0), b"0x00000000");
    }

    #[test]
    fn single_event_zero_timeout_blocks_until_event() {
        use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
        use std::process::{Command, Stdio};
        use std::thread;

        const CHILD_DIR: &str = "INOTIFYTOOLS_SINGLE_EVENT_TEST_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = std::path::PathBuf::from(dir);
            let path = dir.join("event");
            let mut lib = Inotifytools::new();
            assert!(lib.initialize());
            assert!(lib.watch_file(path.as_os_str().as_bytes(), IN_ATTRIB));
            let wd = lib.wd_from_filename(path.as_os_str().as_bytes());
            std::fs::write(dir.join("ready"), b"").unwrap();
            let event = lib.next_event(0).expect("next_event(0) did not return an event");
            assert_eq!(event.wd, wd);
            assert_ne!(event.mask & IN_ATTRIB as u32, 0);
            assert_eq!(lib.error(), 0);
            lib.cleanup();
            return;
        }

        struct FixtureDirectory(std::path::PathBuf);
        impl Drop for FixtureDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!("inotifytools_single_{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let _fixture = FixtureDirectory(dir.clone());
        let path = dir.join("event");
        std::fs::write(&path, b"").unwrap();
        // A subprocess bounds both premature returns and a waiter which never
        // wakes, without leaving a blocked thread in the Rust test process.
        let mut waiter = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "inotify::tests::single_event_zero_timeout_blocks_until_event"])
            .env(CHILD_DIR, &dir)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !dir.join("ready").exists() && started.elapsed() < Duration::from_secs(3) {
            if !matches!(waiter.try_wait(), Ok(None)) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let ready = dir.join("ready").exists();
        thread::sleep(Duration::from_millis(200));
        let blocked = ready && matches!(waiter.try_wait(), Ok(None));
        let produced = blocked
            && std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).is_ok();
        let started = Instant::now();
        let mut status = None;
        while produced && started.elapsed() < Duration::from_secs(3) {
            match waiter.try_wait() {
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Ok(result) => {
                    status = result;
                    break;
                }
                Err(_) => break,
            }
        }
        // Always terminate and reap the child before assertions or cleanup.
        let _ = waiter.kill();
        let reaped = waiter.wait();

        assert!(ready, "the waiter did not finish watch setup");
        assert!(blocked, "next_event(0) returned before a filesystem event");
        assert!(produced, "the event producer failed");
        assert!(status.map_or(false, |s| s.success()), "next_event(0) did not deliver the event");
        assert!(reaped.is_ok());
    }

    #[test]
    fn subsecond_event_timeout() {
        let mut lib = Inotifytools::new();
        assert!(lib.initialize());
        let limit = Duration::from_millis(75);
        let start = Instant::now();
        assert!(lib.next_event_timeout(Some(limit)).is_none());
        assert_eq!(lib.error(), 0);
        assert!(start.elapsed() >= limit);
    }

    fn filtered_events_timeout(inverted: bool) {
        use std::sync::mpsc;
        use std::thread;

        let dir = std::env::temp_dir().join(format!(
            "inotifytools_timeout_{}_{}",
            std::process::id(),
            inverted
        ));
        std::fs::create_dir(&dir).unwrap();
        let mut lib = Inotifytools::new();
        assert!(lib.initialize());
        assert!(lib.watch_file(dir.to_str().unwrap().as_bytes(), IN_CLOSE_WRITE));
        if inverted {
            assert!(lib.ignore_events_by_inverted_regex(Some(b"/target$"), 0, 0));
        } else {
            assert!(lib.ignore_events_by_regex(Some(b"/noise$"), 0, 0));
        }
        let (stop, receiver) = mpsc::channel();
        let noise = dir.join("noise");
        let producer = thread::spawn(move || {
            for _ in 0..25 {
                if receiver.try_recv().is_ok() {
                    return false;
                }
                std::fs::write(&noise, b"noise").unwrap();
                thread::sleep(Duration::from_millis(100));
            }
            true
        });
        let event = lib.next_event(1);
        let error = lib.error();
        let _ = stop.send(());
        let noise_finished = producer.join().unwrap();
        lib.cleanup();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(event.is_none());
        assert_eq!(error, 0);
        assert!(!noise_finished, "timeout waited for the noise stream to finish");
    }

    #[test]
    fn excluded_events_do_not_restart_timeout() {
        filtered_events_timeout(false);
    }

    #[test]
    fn included_events_do_not_restart_timeout() {
        filtered_events_timeout(true);
    }

    fn batched_events_timeout(timeout: c_long) {
        use std::thread;

        let dir = std::env::temp_dir().join(format!(
            "inotifytools_batch_{}_{}",
            std::process::id(),
            timeout
        ));
        std::fs::create_dir(&dir).unwrap();
        let mut lib = Inotifytools::new();
        assert!(lib.initialize());
        assert!(lib.watch_file(dir.to_str().unwrap().as_bytes(), IN_CREATE));
        std::fs::write(dir.join("first"), b"").unwrap();

        // One named event occupies 32 bytes, short of the requested 48.
        // Release a broken batch wait too, so a regression fails instead of
        // hanging the test process forever.
        let second = dir.join("second");
        let producer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(1500));
            std::fs::write(second, b"").unwrap();
        });
        let started = Instant::now();
        let event = lib.next_events(timeout, 3);
        let elapsed = started.elapsed();
        let error = lib.error();
        let first = lib.next_events(0, 1);
        producer.join().unwrap();
        let second = lib.next_events(0, 1);
        lib.cleanup();
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(event.is_none(), "an incomplete batch must respect its timeout");
        assert_eq!(error, 0);
        if timeout > 0 {
            assert!(elapsed >= Duration::from_secs(timeout as u64));
        }
        assert_eq!(first.unwrap().name, b"first");
        assert_eq!(second.unwrap().name, b"second");
    }

    #[test]
    fn incomplete_batch_respects_positive_timeout() {
        batched_events_timeout(1);
    }

    #[test]
    fn incomplete_batch_respects_zero_timeout() {
        batched_events_timeout(0);
    }

    #[test]
    fn snprintf_formats_and_truncates() {
        let dir = std::env::temp_dir().join(format!("inotifytools_rs_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dirb = dir.to_str().unwrap().as_bytes().to_vec();
        let mut lib = Inotifytools::new();
        assert!(lib.initialize());
        if !lib.watch_file(&dirb, IN_CLOSE) {
            // Don't fail on a machine whose inotify watches are exhausted.
            assert_eq!(lib.error(), libc::ENOSPC);
            eprintln!("skipping: inotify watch limit reached");
            return;
        }
        let watched = cat!(dirb, "/");
        let wd = lib.wd_from_filename(&watched);
        assert!(wd > 0);
        assert_eq!(lib.filename_from_wd(wd), watched);

        let mut out = NString::new();
        let mut ev = Event { wd, mask: IN_ACCESS as u32, ..Default::default() };
        lib.snprintf(&mut out, MAX_STRLEN as c_int, &ev, Some(b"Event %e %.e on %w %f %T"));
        assert_eq!(out.as_bytes(), cat!("Event ACCESS ACCESS on ", watched, "  "));

        ev.mask = IN_MODIFY as u32;
        let mut out = NString::new();
        lib.snprintf(&mut out, 10, &ev, Some(b"Event %e %.e on %w %f %T"));
        assert_eq!(&out.buf[..10], b"Event MODI");

        ev.name = b"my_great_file".to_vec();
        ev.len = 14;
        ev.mask = IN_ACCESS as u32;
        let mut out = NString::new();
        lib.snprintf(&mut out, MAX_STRLEN as c_int, &ev, Some(b"%w%f|%c|%%|%n"));
        assert_eq!(out.as_bytes(), cat!(watched, "my_great_file|0|%|\n"));

        let mut out = NString::new();
        assert_eq!(lib.snprintf(&mut out, 100, &ev, Some(b"")), -1);
        assert_eq!(lib.error(), EINVAL);

        assert_eq!(lib.get_num_watches(), 1);
        assert!(lib.remove_watch_by_filename(&watched));
        assert_eq!(lib.get_num_watches(), 0);
        assert_eq!(lib.wd_from_filename(&watched), -1);
        lib.cleanup();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn new_session(tag: &str) -> (Inotifytools, String) {
        let dir = std::env::temp_dir().join(format!("inotifytools_{}_{}", tag, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut lib = Inotifytools::new();
        assert!(lib.initialize());
        (lib, dir.to_str().unwrap().to_string())
    }

    /// Watch a file, creating it if needed.
    fn watch(lib: &mut Inotifytools, path: &str) -> i32 {
        std::fs::write(path, b"").unwrap();
        assert!(lib.watch_file(path.as_bytes(), IN_DELETE_SELF));
        lib.wd_from_filename(path.as_bytes())
    }

    /// Read the events of deleted files, and check that nothing follows.  The
    /// files can be reported in any order while another test starts a process.
    fn expect_deleted(lib: &mut Inotifytools, files: &[(i32, &String)]) {
        let mut masks = vec![vec![]; files.len()];
        for _ in 0..2 * files.len() {
            let event = lib.next_event(5).expect("no event");
            let i = files.iter().position(|f| f.0 == event.wd).expect("other watch");
            assert_eq!(lib.filename_from_wd(event.wd), files[i].1.as_bytes());
            masks[i].push(event.mask);
        }
        for m in masks {
            assert_eq!(m, [IN_DELETE_SELF as u32, IN_IGNORED as u32]);
        }
        assert!(lib.next_event_timeout(Some(Duration::ZERO)).is_none());
    }

    #[test]
    fn deleted_files_are_forgotten() {
        let (mut lib, dir) = new_session("deleted");
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|n| format!("{}/{}", dir, n));
        let wd = watch(&mut lib, &a);
        for _ in 0..2 {
            // `b` is a file of its own, then a second name for `a`.
            let other = watch(&mut lib, &b);
            std::fs::remove_file(&b).unwrap();
            expect_deleted(&mut lib, &[(other, &b)]);
            assert_eq!((lib.watches.len(), lib.extra_ids.len()), (1, 0));
            std::fs::hard_link(&a, &b).unwrap();
            assert_eq!(watch(&mut lib, &b), wd);
            std::fs::remove_file(&b).unwrap();
        }
        // Another file takes the second name, then moves on or is replaced.
        for replaced in [false, true] {
            std::fs::hard_link(&a, &b).unwrap();
            assert_eq!(watch(&mut lib, &b), wd);
            let other = watch(&mut lib, &c);
            std::fs::rename(&c, &b).unwrap();
            lib.set_filename_by_filename(c.as_bytes(), b.as_bytes());
            if replaced {
                std::fs::remove_file(&b).unwrap();
                let new = watch(&mut lib, &b);
                std::fs::remove_file(&b).unwrap();
                expect_deleted(&mut lib, &[(other, &b), (new, &b)]);
            } else {
                std::fs::rename(&b, &d).unwrap();
                lib.set_filename_by_filename(b.as_bytes(), d.as_bytes());
                std::fs::remove_file(&d).unwrap();
                expect_deleted(&mut lib, &[(other, &d)]);
            }
            assert_eq!((lib.watches.len(), lib.extra_ids.len()), (1, 0));
        }
        // Four events are read at once.
        let other = watch(&mut lib, &c);
        std::fs::remove_file(&a).unwrap();
        std::fs::remove_file(&c).unwrap();
        expect_deleted(&mut lib, &[(wd, &a), (other, &c)]);
        assert!(lib.watches.is_empty() && lib.extra_ids.is_empty());
        // Removing a watch by its renamed second name frees both names.
        for stats in [false, true] {
            if stats {
                lib.initialize_stats();
            }
            watch(&mut lib, &a);
            std::fs::hard_link(&a, &b).unwrap();
            watch(&mut lib, &b);
            lib.set_filename_by_filename(b.as_bytes(), b"renamed");
            if stats {
                // Both names can become the same one.
                lib.set_filename_by_filename(a.as_bytes(), b"renamed");
            }
            assert!(lib.remove_watch_by_filename(b"renamed"));
            assert!(lib.watches.is_empty() && lib.extra_ids.is_empty());
            assert_eq!(lib.get_num_watches(), 0);
            assert_eq!(lib.next_event(5).unwrap().mask, IN_IGNORED as u32);
            expect_deleted(&mut lib, &[]);
            std::fs::remove_file(&b).unwrap();
        }
        // A new session gets none of the old one's events, read or not.
        for events in [1, 2, 0] {
            lib.cleanup();
            assert!(lib.initialize());
            let wd = watch(&mut lib, &c);
            expect_deleted(&mut lib, &[]);
            assert_eq!(lib.wd_from_filename(c.as_bytes()), wd);
            std::fs::remove_file(&c).unwrap();
            for _ in 0..events {
                assert_eq!(lib.next_event(5).unwrap().wd, wd);
            }
        }
        lib.cleanup();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unknown_watch_target_cannot_confirm_a_filename() {
        let (mut lib, dir) = new_session("uncertain");
        assert!(lib.watch_file(dir.as_bytes(), IN_CREATE));
        let wd = lib.wd_from_filename(format!("{}/", dir).as_bytes());
        lib.settle_filenames();
        assert!(lib.filenames_match(wd, |_| true));

        // The directory was replaced while its watch was being installed.
        let id = lib.watch_from_wd(wd).unwrap();
        lib.watches.get_mut(&id).unwrap().target = None;
        assert!(!lib.filenames_match(wd, |_| true));
        lib.cleanup();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn only_queued_events_are_returned() {
        let (mut lib, dir) = new_session("queued");
        assert!(lib.watch_file(dir.as_bytes(), IN_CREATE));
        let create = |name: &str| std::fs::write(format!("{}/{}", dir, name), "").unwrap();
        let next = |lib: &mut Inotifytools| {
            lib.next_event_timeout(Some(Duration::from_millis(100))).map(|event| event.name)
        };
        create("a");
        create("b");
        lib.only_queued(true);
        create("c");
        assert_eq!(next(&mut lib).unwrap(), b"a");
        lib.only_queued(true);
        assert_eq!(next(&mut lib).unwrap(), b"b");
        assert!(next(&mut lib).is_none());
        assert_eq!(lib.error(), 0);
        lib.only_queued(false);
        assert_eq!(next(&mut lib).unwrap(), b"c");

        // A new session isn't limited anymore.
        lib.only_queued(true);
        lib.cleanup();
        assert!(lib.initialize());
        assert!(lib.watch_file(dir.as_bytes(), IN_CREATE));
        create("d");
        assert_eq!(next(&mut lib).unwrap(), b"d");
        lib.cleanup();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn filtered_overflow_invalidates_filenames() {
        let mut lib = Inotifytools::new();
        assert!(lib.initialize());
        assert!(lib.ignore_events_by_inverted_regex(Some(b"first$"), 0, 1));
        let round = lib.settle_round;
        // An overflow is next in the read buffer. The filter skips its empty name.
        lib.first_byte = EVENT_SIZE as i32;
        lib.bytes = (2 * EVENT_SIZE) as isize;
        lib.wr_u32(EVENT_SIZE, u32::MAX);
        lib.wr_u32(EVENT_SIZE + 4, IN_Q_OVERFLOW as u32);
        assert!(lib.next_event_timeout(Some(Duration::ZERO)).is_none());
        assert_ne!(lib.settle_round, round);
    }

    #[test]
    fn reused_name_keeps_its_new_watch() {
        let (mut lib, dir) = new_session("reused");
        let names = ["a", "b", "a-old", "b-old"].map(|n| format!("{}/{}", dir, n));
        let [a, b] = [&names[0], &names[1]];
        let wds: Vec<i32> = names.iter().map(|n| watch(&mut lib, n)).collect();
        // Created again before the old watch is forgotten.
        std::fs::remove_file(a).unwrap();
        let new = watch(&mut lib, a);
        expect_deleted(&mut lib, &[(wds[0], a)]);
        assert_eq!(lib.wd_from_filename(a.as_bytes()), new);
        // Another watched file is renamed over it. Its neighbour `b-old` is not.
        std::fs::rename(b, a).unwrap();
        lib.replace_filename(b.as_bytes(), a.as_bytes());
        expect_deleted(&mut lib, &[(new, a)]);
        let now: Vec<i32> = names.iter().map(|n| lib.wd_from_filename(n.as_bytes())).collect();
        assert_eq!(now, [wds[1], -1, wds[2], wds[3]]);
        assert_eq!(lib.watches.len(), 3);
        // Files follow their directory, with or without a trailing slash.
        lib.replace_filename(dir.as_bytes(), b"/new");
        lib.replace_filename(b"/new/", b"/newer/");
        assert_eq!(lib.wd_from_filename(b"/newer/a"), wds[1]);
        lib.cleanup();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exchanged_names_swap_their_watches() {
        for stats in [false, true] {
            let (mut lib, dir) = new_session("exchanged");
            if stats {
                lib.initialize_stats();
            }
            let names = ["c", "a/", "b/", "a/f", "b/f"].map(|n| format!("{}/{}", dir, n));
            let [c, a, b, af, bf] = &names;
            std::fs::create_dir_all(a).unwrap();
            std::fs::create_dir_all(b).unwrap();
            let wd = watch(&mut lib, c);
            // `b/f` is a second name for `c`.
            std::fs::hard_link(c, bf).unwrap();
            assert!(lib.watch_files(&[a.as_bytes(), b.as_bytes()], IN_DELETE_SELF));
            let old = [watch(&mut lib, af), watch(&mut lib, bf)];
            assert_eq!(old[1], wd);
            let wds =
                |lib: &Inotifytools| [a, b, af, bf].map(|n| lib.wd_from_filename(n.as_bytes()));
            let before = wds(&lib);
            for _ in 0..2 {
                lib.replace_filename(a.as_bytes(), b.as_bytes());
                lib.replace_filename(b.as_bytes(), a.as_bytes());
                assert_eq!(wds(&lib), [before[1], before[0], before[3], before[2]]);
                assert_eq!(lib.filename_from_wd(before[0]), b.as_bytes());
                assert_eq!(lib.filename_from_wd(before[1]), a.as_bytes());
                for n in [["a/", "b/"], ["b/", "a/"], ["a/f", "b/f"], ["b/f", "a/f"]] {
                    let [from, to] = n.map(|n| format!("{}/{}", dir, n));
                    lib.set_filename_by_filename(from.as_bytes(), to.as_bytes());
                }
                assert_eq!(wds(&lib), before);
            }
            // Renamed over another file and then to a new name is not an exchange.
            lib.set_filename_by_filename(a.as_bytes(), b.as_bytes());
            lib.set_filename_by_filename(b.as_bytes(), b"moved");
            assert_eq!(lib.wd_from_filename(b"moved"), before[0]);
            lib.set_filename_by_wd(before[0], a.as_bytes());
            lib.set_filename_by_wd(before[1], b.as_bytes());
            // Neither is renaming it back over a new file with the old name, even if
            // it was already moved on.
            std::fs::rename(af, bf).unwrap();
            lib.set_filename_by_filename(af.as_bytes(), bf.as_bytes());
            let new = watch(&mut lib, af);
            std::fs::rename(bf, af).unwrap();
            let next = format!("{}/next", dir);
            std::fs::rename(af, &next).unwrap();
            lib.set_filename_by_filename(bf.as_bytes(), af.as_bytes());
            std::fs::rename(&next, af).unwrap();
            assert_eq!(wds(&lib), [before[0], before[1], before[2], -1]);
            expect_deleted(&mut lib, &[(new, af)]);
            // Nor is moving it back while the other file lives on as `c`.
            std::fs::hard_link(c, bf).unwrap();
            assert_eq!(watch(&mut lib, bf), wd);
            for n in [[af, bf], [bf, af]] {
                std::fs::rename(n[0], n[1]).unwrap();
                lib.set_filename_by_filename(n[0].as_bytes(), n[1].as_bytes());
            }
            assert_eq!(wds(&lib), [before[0], before[1], before[2], -1]);
            // Nor once the other file is gone.
            std::fs::hard_link(c, bf).unwrap();
            assert_eq!(watch(&mut lib, bf), wd);
            std::fs::remove_file(c).unwrap();
            std::fs::rename(af, bf).unwrap();
            lib.set_filename_by_filename(af.as_bytes(), bf.as_bytes());
            expect_deleted(&mut lib, &[(wd, c)]);
            for _ in 0..2 {
                lib.set_filename_by_filename(bf.as_bytes(), af.as_bytes());
                assert_eq!(wds(&lib), [before[0], before[1], before[2], -1]);
                lib.set_filename_by_filename(af.as_bytes(), bf.as_bytes());
            }
            lib.cleanup();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn fanotify_does_not_change_later_inotify_counts() {
        let (mut lib, dir) = new_session("counts");
        let files = ["first", "a", "b"].map(|n| format!("{}/{}", dir, n));
        std::os::unix::fs::symlink("a", &files[0]).unwrap();
        for f in &files[1..] {
            std::fs::write(f, b"").unwrap();
        }
        for (fanotify, watched) in [(true, &files[..1]), (false, &files[1..])] {
            lib.cleanup();
            let ready = lib.init(fanotify, WatchScope::Inode, 0)
                && watched.iter().all(|f| lib.watch_file(f.as_bytes(), IN_ATTRIB));
            if !ready {
                assert!(fanotify); // It isn't supported everywhere.
                continue;
            }
            lib.initialize_stats();
            let last = watched.last().unwrap();
            // Our own fanotify events are skipped.
            assert!(std::process::Command::new("touch").arg(last).status().unwrap().success());
            lib.next_event(5).expect("no event");
            assert_eq!(lib.get_stat_total(IN_ATTRIB), 1);
            let sorted = lib.watches_sorted_by_event(0);
            assert!(!sorted.iter().any(|(w, _)| Some(w.0) == lib.event_watch));
            if !fanotify {
                assert_eq!(lib.get_stat_by_filename(last.as_bytes(), IN_ATTRIB), 1);
            }
        }
        lib.cleanup();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn event_paths_do_not_hide_watches() {
        let (mut lib, dir) = new_session("event-path");
        let dir = std::fs::canonicalize(dir).unwrap().into_os_string().into_string().unwrap();
        let [link, file, old] = ["link", "file", "old"].map(|n| format!("{}/{}", dir, n));
        let touch = |f: &str| {
            assert!(std::process::Command::new("touch").arg(f).status().unwrap().success());
        };
        touch(&file);
        std::os::unix::fs::symlink("file", &link).unwrap();
        lib.cleanup();
        if lib.init(true, WatchScope::Inode, 0) && lib.watch_file(link.as_bytes(), IN_ATTRIB) {
            lib.initialize_stats();
            touch(&file);
            let wd = lib.next_event(5).expect("no event").wd;
            // With a fid, the path was found by its directory, as usually for root.
            if lib.watch_from_wd(wd).map_or(false, |id| lib.watch(id).fid.is_none()) {
                assert_eq!(lib.filename_from_wd(wd), file.as_bytes());
                assert_eq!(lib.wd_from_filename(file.as_bytes()), -1);
                assert_eq!(lib.get_num_watches(), 1);
                assert_eq!(lib.get_stat_by_wd(wd, IN_ATTRIB), -1);
                lib.set_filename_by_wd(wd, b"renamed");
                assert_eq!(lib.wd_from_filename(b"renamed"), -1);
                assert!(lib.remove_watch_by_wd(wd)); // no such watch
                assert_eq!(lib.filename_from_wd(wd), file.as_bytes());

                std::fs::rename(&file, &old).unwrap();
                touch(&file);
                assert!(lib.watch_file(file.as_bytes(), IN_ATTRIB));
                for f in [&old, &file] {
                    touch(f);
                    let wd = lib.next_event(5).expect("no event").wd;
                    assert_ne!(wd, lib.wd_from_filename(file.as_bytes()));
                    assert_eq!(lib.get_num_watches(), 2);
                }
                assert_eq!(lib.get_stat_by_filename(link.as_bytes(), IN_ATTRIB), 2);
                assert_eq!(lib.get_stat_by_filename(file.as_bytes(), IN_ATTRIB), 1);
            }
        }
        lib.cleanup();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exchanges_can_be_told_late() {
        let (mut lib, dir) = new_session("late");
        let [a, b, tmp] = &["a", "b", "tmp"].map(|n| format!("{}/{}", dir, n));
        let mut wds = [a, b].map(|n| watch(&mut lib, n));
        for count in [2, 1] {
            for _ in 0..count {
                for (from, to) in [(a, tmp), (b, a), (tmp, b)] {
                    std::fs::rename(from, to).unwrap();
                }
            }
            for _ in 0..count {
                lib.set_filename_by_filename(a.as_bytes(), b.as_bytes());
                lib.set_filename_by_filename(b.as_bytes(), a.as_bytes());
                wds.swap(0, 1);
                assert_eq!([a, b].map(|n| lib.wd_from_filename(n.as_bytes())), wds);
                assert_eq!(wds.map(|wd| lib.filename_from_wd(wd)), [a, b].map(|n| n.as_bytes()));
            }
        }
        lib.cleanup();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deleted_files_do_not_affect_renamed_folders() {
        for stats in [false, true] {
            let (mut lib, dir) = new_session("folders");
            if stats {
                lib.initialize_stats();
            }
            let names = ["a/", "b/", "a/f", "b/f", "b/g", "a/g", "b/h", "a/h"]
                .map(|n| format!("{}/{}", dir, n));
            let [a, b, af, bf, bg, ag, bh, ah] = &names;
            std::fs::create_dir_all(a).unwrap();
            std::fs::create_dir_all(b).unwrap();
            assert!(lib.watch_files(&[a.as_bytes(), b.as_bytes()], IN_DELETE_SELF));
            let [f, old, g] = [af, bf, bg].map(|n| watch(&mut lib, n));
            std::fs::remove_file(bf).unwrap();
            expect_deleted(&mut lib, &[(old, bf)]);
            // The folders are exchanged when only one of them has `f`.
            lib.replace_filename(a.as_bytes(), b.as_bytes());
            lib.replace_filename(b.as_bytes(), a.as_bytes());
            assert_eq!(lib.filename_from_wd(f), bf.as_bytes());
            assert_eq!([bf, ag].map(|n| lib.wd_from_filename(n.as_bytes())), [f, g]);
            // A file is renamed between the two halves of an exchange.
            lib.replace_filename(a.as_bytes(), b.as_bytes());
            lib.replace_filename(bf.as_bytes(), bh.as_bytes());
            lib.replace_filename(b.as_bytes(), a.as_bytes());
            assert_eq!(lib.filename_from_wd(f), ah.as_bytes());
            lib.set_filename_by_wd(f, bf.as_bytes());
            // The folder of a deleted file gets a name that has a new `f`.
            std::fs::remove_file(af).unwrap();
            for mask in [IN_DELETE_SELF, IN_IGNORED] {
                assert_eq!(lib.next_event(5).unwrap().mask, mask as u32);
            }
            let new = watch(&mut lib, af);
            lib.replace_filename(b.as_bytes(), a.as_bytes());
            assert_eq!(lib.wd_from_filename(af.as_bytes()), new);
            expect_deleted(&mut lib, &[]);
            assert_eq!(lib.wd_from_filename(af.as_bytes()), new);
            lib.cleanup();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
