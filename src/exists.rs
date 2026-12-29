//! One-shot path conditions. Events are hints to inspect the path again.
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{output_error, Opts};
use crate::common::{EXIT_FAILURE, EXIT_SUCCESS, EXIT_TIMEOUT};
use inotifytools::consts::*;
use inotifytools::{cat, Inotifytools};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PathType {
    File,
    Dir,
    Symlink,
    Socket,
    Fifo,
    Block,
    Char,
}

impl PathType {
    pub(super) fn parse(value: &[u8]) -> Option<Self> {
        Some(match value {
            b"file" => Self::File,
            b"dir" => Self::Dir,
            b"symlink" => Self::Symlink,
            b"socket" => Self::Socket,
            b"fifo" => Self::Fifo,
            b"block" => Self::Block,
            b"char" => Self::Char,
            _ => return None,
        })
    }

    pub(super) fn matches(self, mode: libc::mode_t) -> bool {
        let kind = match self {
            Self::File => libc::S_IFREG,
            Self::Dir => libc::S_IFDIR,
            Self::Symlink => libc::S_IFLNK,
            Self::Socket => libc::S_IFSOCK,
            Self::Fifo => libc::S_IFIFO,
            Self::Block => libc::S_IFBLK,
            Self::Char => libc::S_IFCHR,
        };
        mode & libc::S_IFMT == kind
    }
}

fn missing(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR))
}

fn path_matches(path: &Path, follow: bool, kind: Option<PathType>) -> io::Result<bool> {
    // Use the original spelling here. In particular, "file/" requires a directory.
    let result = if follow { fs::metadata(path) } else { fs::symlink_metadata(path) };
    match result {
        Ok(meta) => Ok(kind.map_or(true, |k| k.matches(meta.mode() as libc::mode_t))),
        Err(e) if missing(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Preserve .. components, which may traverse symlinks.
pub(super) fn ancestor_prefixes(path: &Path) -> Vec<PathBuf> {
    let mut prefix = PathBuf::new();
    let mut prefixes = vec![PathBuf::from(if path.is_absolute() { "/" } else { "." })];
    if path.is_absolute() {
        prefix.push("/");
    }
    for component in path.components() {
        if matches!(component, std::path::Component::Normal(_) | std::path::Component::ParentDir) {
            prefix.push(component);
            prefixes.push(prefix.clone());
        }
    }
    prefixes
}

const SELF_EVENTS: i32 = IN_DELETE_SELF | IN_MOVE_SELF;
const CHILD_EVENTS: i32 = IN_DELETE | IN_MOVED_FROM | IN_CREATE | IN_MOVED_TO;

#[derive(PartialEq)]
struct Watch {
    path: PathBuf,
    dev: u64,
    ino: u64,
    mask: i32,
}

// Track ancestor moves too: moving a grandparent does not move the parent inode.
// Only the deepest directory and symlink parents need child notifications.
fn watches(path: &Path, follow: bool) -> io::Result<Vec<Watch>> {
    let mut result: Vec<Watch> = Vec::new();
    let mut pending = path.to_owned();
    // Linux follows at most 40 symlinks in a path lookup.
    for _ in 0..=40 {
        let prefixes = ancestor_prefixes(&pending);
        let mut link = None;
        for (i, prefix) in prefixes.iter().enumerate() {
            let meta = match fs::symlink_metadata(prefix) {
                Ok(meta) => meta,
                Err(e) if missing(&e) => break,
                Err(e) => return Err(e),
            };
            let last = i + 1 == prefixes.len();
            if meta.is_symlink() && (!last || follow) {
                // canonicalize cannot resolve dangling links. Follow one link at
                // a time so we can watch both the entry and its destination.
                let mut dest = prefix.parent().unwrap().join(fs::read_link(prefix)?);
                let full = prefixes.last().unwrap();
                let tail = full.strip_prefix(prefix).unwrap();
                if !tail.as_os_str().is_empty() {
                    dest.push(tail);
                }
                link = Some(dest);
                break;
            }
            // Links have already been resolved as needed. Never follow a
            // replacement link that races with inotify_add_watch, and ensure
            // directory prefixes cannot attach to a swapped non-directory.
            let watch = Watch {
                path: prefix.clone(),
                dev: meta.dev(),
                ino: meta.ino(),
                mask: SELF_EVENTS | IN_DONT_FOLLOW | IN_ONLYDIR,
            };
            if last || !meta.is_dir() {
                if let Some(parent) = result.last_mut() {
                    parent.mask |= CHILD_EVENTS;
                } else if meta.is_dir() {
                    result.push(watch);
                }
                return Ok(result);
            }
            result.push(watch);
        }
        if let Some(parent) = result.last_mut() {
            parent.mask |= CHILD_EVENTS;
        }
        match link {
            Some(dest) => pending = dest,
            None => return Ok(result),
        }
    }
    Err(io::Error::from_raw_os_error(libc::ELOOP))
}

fn install(plan: &[Watch]) -> io::Result<Inotifytools> {
    let mut lib = Inotifytools::new();
    // wait_for_path() tries again itself, and checks the timeout in between.
    lib.watch_retries = 0;
    if !lib.initialize() {
        return Err(io::Error::from_raw_os_error(lib.error()));
    }
    for watch in plan {
        // Different prefixes can name the same inode.
        if !lib.watch_file(watch.path.as_os_str().as_bytes(), watch.mask | IN_MASK_ADD) {
            return Err(io::Error::from_raw_os_error(lib.error()));
        }
    }
    Ok(lib)
}

fn wait_for_path(o: &Opts, path: &Path, wanted: bool) -> io::Result<i32> {
    let start = Instant::now();
    let limit = (o.timeout > 0).then(|| Duration::from_secs(o.timeout as u64));
    let follow = !o.no_dereference && o.path_type != Some(PathType::Symlink);
    // Even lstat follows a link when it is a directory component.
    let name = path.as_os_str().as_bytes();
    let follow_links = follow || name.ends_with(b"/") || name.ends_with(b"/.");
    let mut active = None;
    let mut announced = false;
    let mut starting = true;
    loop {
        if limit.map_or(false, |d| start.elapsed() >= d) {
            return Ok(EXIT_TIMEOUT);
        }
        if path_matches(path, follow, o.path_type)? == wanted {
            return Ok(EXIT_SUCCESS);
        }
        if starting && o.quiet == 0 {
            output_error(o.syslog, cat!("Setting up watches.\n"));
            starting = false;
        }
        let plan = match watches(path, follow_links) {
            // read_link can race with removal or replacement by a non-link.
            Err(e) if missing(&e) || e.raw_os_error() == Some(libc::EINVAL) => continue,
            other => other?,
        };
        let lib = match &mut active {
            Some((current, lib)) if *current == plan => lib,
            _ => {
                // Install before dropping old watches, then recheck both the
                // condition and the prefix identities before ever sleeping.
                match install(&plan) {
                    Ok(lib) => active = Some((plan, lib)),
                    Err(e) if missing(&e) => continue,
                    Err(e) => return Err(e),
                }
                continue;
            }
        };
        if !announced && o.quiet == 0 {
            output_error(o.syslog, cat!("Watches established.\n"));
            announced = true;
        }
        let remaining = limit.map(|d| d.saturating_sub(start.elapsed()));
        if remaining == Some(Duration::ZERO) {
            return Ok(EXIT_TIMEOUT);
        }
        match lib.next_event_timeout(remaining) {
            Some(event)
                if event.mask as i32
                    & (IN_IGNORED | IN_Q_OVERFLOW | IN_MOVE_SELF | IN_DELETE_SELF)
                    != 0 =>
            {
                active = None;
            }
            Some(_) => {}
            None if lib.error() == 0 => return Ok(EXIT_TIMEOUT),
            None => return Err(io::Error::from_raw_os_error(lib.error())),
        }
    }
}

pub(super) fn wait(o: &Opts, name: &[u8], wanted: bool) -> i32 {
    if o.timeout < 0 {
        output_error(o.syslog, cat!("Negative timeout specified - abort!\n"));
        return EXIT_FAILURE;
    }
    match wait_for_path(o, Path::new(OsStr::from_bytes(name)), wanted) {
        Ok(status) => status,
        Err(e) => {
            output_error(o.syslog, cat!("Couldn't watch ", name, ": ", e.to_string(), "\n"));
            EXIT_FAILURE
        }
    }
}
