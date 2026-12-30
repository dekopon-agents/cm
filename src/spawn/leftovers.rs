//! What a harness run started and left running, in whatever process group.
//!
//! cm marks the harness's environment, which every process under it inherits. macOS hides the
//! environment of the programs in `/bin` and `/usr/bin`, so while the harness runs cm also looks
//! at what descends from it and remembers their process groups: a process whose parent has ended
//! keeps its group.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{CleanupError, ProcessGroup, Spec};

/// The runs a process is under, outermost first and separated by `/`, each `<launch>:<random>`.
/// The random part keeps apart two runs that were given one launch id by hand.
const RUNS: &str = "CM_HARNESS_RUN";

/// What a worker starts and others share, by program and first arguments. These stay, with
/// what they started.
const SHARED: [(&str, &[&str]); 2] = [
    ("kache-engine", &["daemon", "run"]),
    ("git", &["fsmonitor--daemon"]),
];

/// How often a running harness's descendants are looked at. Reading 700 processes takes about
/// half a millisecond on a Mac.
const EVERY: Duration = Duration::from_millis(250);

/// How long killed processes may take to be gone.
const GONE: Duration = Duration::from_secs(10);

/// One harness run's mark, and whom to name when it left something.
pub(crate) struct Run {
    mark: String,
    who: String,
    temp: Option<tempfile::TempDir>,
}

impl Run {
    pub(crate) fn new(launch: Option<&str>, card: Option<&str>) -> Result<Self, crate::Error> {
        let named = [("launch", launch), ("card", card)];
        let who: Vec<String> = (named.iter())
            .filter_map(|(what, name)| name.map(|name| format!("{what} {name}")))
            .collect();
        let id =
            crate::Id::random().map_err(|e| crate::Error::Input(format!("no randomness: {e}")))?;
        let mark = format!("{}:{id}", launch.unwrap_or("none"));
        let temp = launch
            .map(|_| temporary(&mark))
            .transpose()
            .map_err(|e| crate::Error::io(&std::env::temp_dir(), e))?;
        Ok(Self {
            mark,
            temp,
            who: if who.is_empty() {
                "a run with no launch".to_owned()
            } else {
                who.join(", ")
            },
        })
    }

    pub(super) fn mark(&self, command: &mut Spec) {
        let mut runs = std::env::var_os(RUNS).map_or_else(OsString::new, |mut outer| {
            outer.push("/");
            outer
        });
        runs.push(&self.mark);
        command.env(RUNS, runs);
        if let Some(temp) = &self.temp {
            command.env("TMPDIR", temp.path().join(TEMP));
        }
    }
}

/// Keep the mark outside TMPDIR so even a run that empties it can be found after a crash.
/// Including both separators, /cm.XXXXXX/t leaves room for Unix socket names on a Mac.
const PREFIX: &str = "cm.";
const RANDOM: usize = 6;
const OWNER: &str = "cm-harness-run";
const TEMP: &str = "t";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    mark: String,
    shared: HashSet<(libc::pid_t, u64)>,
    contents: Contents,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Contents {
    Worker,
    Emptied,
}

impl Owner {
    fn save(&self, dir: &Path) -> io::Result<()> {
        let file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&file, self)?;
        file.persist(dir.join(OWNER))?;
        Ok(())
    }
}

fn temporary(mark: &str) -> io::Result<tempfile::TempDir> {
    let dir = tempfile::Builder::new()
        .prefix(PREFIX)
        .rand_bytes(RANDOM)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir.path().join(TEMP))?;
    Owner {
        mark: mark.to_owned(),
        shared: HashSet::new(),
        contents: Contents::Worker,
    }
    .save(dir.path())?;
    Ok(dir)
}

/// Never take a path from the marker or follow a link in the shared temporary folder.
fn owner(dir: &Path) -> io::Result<Option<Owner>> {
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Ok(None);
    }
    let file = dir.join(OWNER);
    if !file.symlink_metadata()?.is_file() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_reader(fs::File::open(file)?)?))
}

// A process may be all that remains of a run, or just its folder may remain.
type Runs = BTreeMap<String, Option<PathBuf>>;

/// A dead worker may have left only files. As with live processes, these are candidates
/// until the loop holds the launch's log locks.
pub(crate) fn launches() -> io::Result<BTreeMap<String, Runs>> {
    let mut launches = BTreeMap::<String, Runs>::new();
    for start in pids()?.into_iter().filter_map(Start::read) {
        for run in start.runs() {
            if let Ok(run) = std::str::from_utf8(run)
                && let Some((launch, _)) = run.rsplit_once(':')
            {
                launches
                    .entry(launch.to_owned())
                    .or_default()
                    .entry(run.to_owned())
                    .or_default();
            }
        }
    }
    if let Err(error) = find_folders(&mut launches) {
        tracing::info!("cm run: cannot look for agents' temporary folders: {error}");
    }
    Ok(launches)
}

fn find_folders(launches: &mut BTreeMap<String, Runs>) -> io::Result<()> {
    for entry in fs::read_dir(std::env::temp_dir())? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if !name.starts_with(PREFIX.as_bytes()) || name.len() != PREFIX.len() + RANDOM {
            continue;
        }
        let dir = entry.path();
        let mark = match owner(&dir) {
            Ok(Some(owner)) => owner.mark,
            Ok(None) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::info!("cm run: cannot read the owner of {}: {e}", dir.display());
                continue;
            }
        };
        if let Some((launch, id)) = mark.split_once(':')
            && id.len() == 32
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && launch.parse::<crate::Id>().is_ok()
        {
            launches
                .entry(launch.to_owned())
                .or_default()
                .insert(mark, Some(dir));
        }
    }
    Ok(())
}

/// Follow each run separately. A shared daemon may be identifiable only by its parent,
/// and another run of the same launch has a different temporary folder.
pub(crate) fn end_run(mark: String, dir: Option<PathBuf>) -> Ended {
    let mut family = Family {
        mark,
        ..Family::default()
    };
    let ended = family.end();
    if ended.trouble.is_none()
        && let Some(dir) = dir
        && let Err(error) = family.clean(&dir)
    {
        tracing::info!("cm run: cleaning {}: {error}", dir.display());
    }
    ended
}

/// The processes that came from a run.
#[derive(Default)]
struct Family {
    /// The run's own part of [`RUNS`].
    mark: String,
    /// The groups its live processes are in, each with its leader's start if the leader was
    /// there when the group was first seen.
    groups: BTreeMap<libc::pid_t, Option<u64>>,
    ended: BTreeMap<(libc::pid_t, u64), String>,
    /// Only the worker records sightings while it watches the harness.
    temp: Option<PathBuf>,
    shared: HashSet<(libc::pid_t, u64)>,
}

/// Follows one running harness.
pub(super) struct Watch {
    who: String,
    family: Family,
    next: Instant,
}

impl Watch {
    /// `group` is the harness's own, whose leader cm holds.
    pub(super) fn new(run: Run, group: ProcessGroup) -> Self {
        let leader = Process::read(group.0).unwrap_or_else(|cause| {
            eprintln!("cm work: {}: {}", run.who, CleanupError::Looking(cause));
            None
        });
        Self {
            who: run.who,
            family: Family {
                temp: run.temp.map(tempfile::TempDir::keep),
                mark: run.mark,
                groups: BTreeMap::from([(group.0, leader.map(|leader| leader.started))]),
                ..Family::default()
            },
            next: Instant::now(),
        }
    }

    /// Remember the groups in use now, at most once every [`EVERY`].
    pub(super) fn look(&mut self) {
        if Instant::now() >= self.next {
            self.look_now();
        }
    }

    /// Ending a parent orphans its children, so this comes before any signal.
    pub(super) fn look_now(&mut self) -> Vec<Process> {
        let looked = self.family.look(false);
        self.next = Instant::now() + EVERY;
        looked.unwrap_or_else(|cause| {
            eprintln!("cm work: {}: {}", self.who, CleanupError::Looking(cause));
            // Said once an hour, not four times a second.
            self.next += Duration::from_secs(3600);
            Vec::new()
        })
    }

    /// Count what is about to be ended with the harness's group, but for `own`: the harness
    /// and the group's leader, which the worker did not start.
    pub(super) fn count(&mut self, own: [libc::pid_t; 2]) {
        for process in self.look_now() {
            if !own.contains(&process.pid) {
                self.family.ended.insert(process.key(), process.name);
            }
        }
    }

    /// Once the harness's group is gone: end the rest, and say so if there was any.
    pub(super) fn end(mut self, group_gone: bool) {
        let ended = self.family.end();
        if group_gone
            && ended.trouble.is_none()
            && let Some(dir) = &self.family.temp
            && let Err(error) = self.family.clean(dir)
        {
            eprintln!("cm work: {}: cleaning {}: {error}", self.who, dir.display());
        }
        if ended.any() {
            eprintln!("cm work: {}: {ended}", self.who);
        }
    }
}

impl Family {
    /// The run's live processes, without what is [`SHARED`]. Reading every process's
    /// environment for the mark costs several times the rest, so only `marked` does it.
    fn look(&mut self, marked: bool) -> io::Result<Vec<Process>> {
        // One that cannot be read is another user's, which cm could not end either.
        let all: Vec<Process> = (pids()?.into_iter())
            .filter_map(|pid| Process::read(pid).ok().flatten())
            .collect();
        let starts: HashMap<_, _> = all.iter().map(|p| (p.pid, p.started)).collect();
        // An id is given out again only once its group is empty, and these are looked at too
        // often for that to go unseen. A leader that is not the one first seen says it did.
        let mut groups: BTreeSet<_> = (self.groups.iter())
            .filter(|(group, first)| starts.get(group).is_none_or(|now| Some(*now) == **first))
            .map(|(group, _)| *group)
            .collect();
        let mut found: HashSet<_> = (all.iter())
            .filter(|p| marked && p.carries(&self.mark))
            .map(|p| p.pid)
            .collect();
        groups.extend(
            all.iter()
                .filter(|p| found.contains(&p.pid))
                .map(|p| p.group),
        );
        loop {
            let before = found.len();
            for p in &all {
                if found.contains(&p.parent) || groups.contains(&p.group) {
                    found.insert(p.pid);
                    groups.insert(p.group);
                }
            }
            if found.len() == before {
                break;
            }
        }
        let mut shared: HashSet<_> = (all.iter())
            .filter(|p| found.contains(&p.pid) && p.is_shared())
            .map(|p| p.pid)
            .collect();
        loop {
            let before = shared.len();
            for p in &all {
                if shared.contains(&p.parent) || shared.contains(&p.group) {
                    shared.insert(p.pid);
                }
            }
            if shared.len() == before {
                break;
            }
        }
        // A shared program's group drops out of the search below. Remember the process
        // itself even where macOS hides its environment on the final look.
        let live: HashSet<_> = all
            .iter()
            .filter(|p| shared.contains(&p.pid) || self.shared.contains(&p.key()))
            .map(Process::key)
            .collect();
        if live != self.shared {
            self.shared = live;
            if let Some(dir) = &self.temp
                && let Err(error) = self.remember(dir)
            {
                eprintln!(
                    "cm work: recording shared processes in {}: {error}",
                    dir.display()
                );
            }
        }
        let mut left = all;
        left.retain(|p| found.contains(&p.pid) && !shared.contains(&p.pid));
        // This also forgets the groups that are empty, or only a shared program's.
        self.groups = (left.iter())
            .map(|p| {
                let first = self.groups.get(&p.group).copied();
                (p.group, first.unwrap_or(starts.get(&p.group).copied()))
            })
            .collect();
        Ok(left)
    }

    /// A killed worker cannot pass its sightings on at cleanup time.
    fn remember(&self, dir: &Path) -> io::Result<()> {
        if let Some(mut owner) = owner(dir)?
            && owner.mark == self.mark
        {
            owner.shared.clone_from(&self.shared);
            owner.save(dir)?;
        }
        Ok(())
    }

    fn clean(&self, dir: &Path) -> io::Result<()> {
        // The worker might have finished between discovery and taking the log lock.
        let mut owner = match owner(dir) {
            Ok(Some(found)) if found.mark == self.mark => found,
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut live = self.shared.clone();
        for (pid, start) in owner.shared {
            if Process::read(pid)?.is_some_and(|p| p.started == start) {
                live.insert((pid, start));
            }
        }
        owner.shared = live;
        if owner.shared.is_empty() {
            // Keep the marker until all the worker's files have gone.
            clean_temp(dir, |tmp| match fs::remove_dir_all(tmp) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            })?;
            return fs::remove_dir_all(dir);
        }
        // Later passes leave anything the daemon has created since cleanup alone.
        if matches!(owner.contents, Contents::Emptied) {
            return Ok(());
        }
        clean_temp(dir, empty)?;
        owner.contents = Contents::Emptied;
        owner.save(dir)
    }

    /// Kill until a look finds none: a process can fork while it is being killed.
    fn end(&mut self) -> Ended {
        let until = Instant::now() + GONE;
        let mut refused = None;
        let trouble = loop {
            let left = match self.look(true) {
                Ok(left) if left.is_empty() => break None,
                Ok(left) => left,
                Err(cause) => break Some(CleanupError::Looking(cause)),
            };
            if Instant::now() >= until {
                for process in &left {
                    self.ended.remove(&process.key());
                }
                break Some(CleanupError::StillRunning {
                    left: left.len(),
                    cause: refused,
                });
            }
            for process in left {
                if let Err(cause) = process.kill() {
                    refused = Some(cause);
                }
                self.ended.insert(process.key(), process.name);
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        Ended {
            count: self.ended.len(),
            names: std::mem::take(&mut self.ended).into_values().collect(),
            trouble,
        }
    }
}

fn empty(tmp: &Path) -> io::Result<()> {
    if !tmp.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    for entry in fs::read_dir(tmp)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// An interrupted test may leave nonempty read-only directories. Repair the remaining
/// tree once, keeping the marker and its parent outside both the repair and the retry.
fn clean_temp(dir: &Path, clean: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    let tmp = dir.join(TEMP);
    match clean(&tmp) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            allow_removal(dir)?;
            clean(&tmp)
        }
        result => result,
    }
}

fn allow_removal(dir: &Path) -> io::Result<()> {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, fchmod, fstat, open, openat, statat};

    // Open each child relative to its parent. Check ownership and change permissions
    // on the same descriptor, even if a daemon replaces an entry with a link.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let uid = rustix::process::geteuid().as_raw();
    let visit = |fd| -> io::Result<Option<Dir>> {
        let stat = fstat(&fd)?;
        if stat.st_uid != uid {
            return Ok(None);
        }
        let mode = Mode::from_raw_mode(stat.st_mode);
        if !mode.contains(Mode::RWXU) {
            fchmod(&fd, mode | Mode::RWXU)?;
        }
        Ok(Some(Dir::new(fd)?))
    };
    let parent = open(dir, flags, Mode::empty())?;
    let mut stack = Vec::new();
    stack.extend(visit(openat(parent, TEMP, flags, Mode::empty())?)?);
    while let Some(dir) = stack.last_mut() {
        let Some(entry) = dir.next() else {
            stack.pop();
            continue;
        };
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let kind = match entry.file_type() {
            FileType::Unknown => {
                let stat = statat(dir.fd()?, name, AtFlags::SYMLINK_NOFOLLOW)?;
                FileType::from_raw_mode(stat.st_mode)
            }
            kind => kind,
        };
        if kind == FileType::Directory {
            let child = openat(dir.fd()?, name, flags, Mode::empty())?;
            stack.extend(visit(child)?);
        }
    }
    Ok(())
}

/// What was ended, by program name only: arguments can be private.
pub(crate) struct Ended {
    count: usize,
    names: BTreeSet<String>,
    trouble: Option<CleanupError>,
}

impl Ended {
    pub(crate) fn any(&self) -> bool {
        self.count > 0 || self.trouble.is_some()
    }
}

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.count > 0 {
            let processes = if self.count == 1 {
                "process"
            } else {
                "processes"
            };
            let names: Vec<_> = self.names.iter().map(String::as_str).collect();
            write!(
                f,
                "ended {} {processes} the agent left running: {}",
                self.count,
                names.join(", ").escape_debug()
            )?;
        }
        match &self.trouble {
            Some(trouble) if self.count > 0 => write!(f, "; {trouble}"),
            Some(trouble) => trouble.fmt(f),
            None => Ok(()),
        }
    }
}

/// A live process: one that has exited and waits for its parent is none.
pub(super) struct Process {
    pid: libc::pid_t,
    parent: libc::pid_t,
    pub(super) group: libc::pid_t,
    /// In the system's own unit. With the id it names one process.
    started: u64,
    name: String,
}

/// What a process was started with.
struct Start {
    args: Vec<Vec<u8>>,
    /// Empty where the system hides it.
    env: Vec<Vec<u8>>,
}

impl Start {
    /// The runs in its [`RUNS`].
    fn runs(&self) -> impl Iterator<Item = &[u8]> {
        (self.env.iter())
            .filter_map(|entry| entry.strip_prefix(RUNS.as_bytes())?.strip_prefix(b"="))
            .flat_map(|runs| runs.split(|byte| *byte == b'/'))
    }
}

impl Process {
    fn key(&self) -> (libc::pid_t, u64) {
        (self.pid, self.started)
    }

    fn carries(&self, mark: &str) -> bool {
        Start::read(self.pid).is_some_and(|start| start.runs().any(|run| run == mark.as_bytes()))
    }

    fn is_shared(&self) -> bool {
        let Some(Start { args, .. }) = Start::read(self.pid) else {
            return false;
        };
        let Some((program, rest)) = args.split_first() else {
            return false;
        };
        let program = program.rsplit(|byte| *byte == b'/').next();
        SHARED.iter().any(|(name, first)| {
            program == Some(name.as_bytes())
                && rest.len() >= first.len()
                && rest
                    .iter()
                    .zip(*first)
                    .all(|(arg, first)| arg == first.as_bytes())
        })
    }

    #[allow(unsafe_code, reason = "end one process shown to come from the run")]
    fn kill(&self) -> io::Result<()> {
        // The id may have gone to another process since the look.
        if Self::read(self.pid)?.is_none_or(|now| now.started != self.started) {
            return Ok(());
        }
        // SAFETY: The id is positive, so this signals one process.
        if unsafe { libc::kill(self.pid, libc::SIGKILL) } == -1 {
            let cause = io::Error::last_os_error();
            if cause.raw_os_error() != Some(libc::ESRCH) {
                return Err(cause);
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "macOS lists processes through libproc and sysctl"
)]
mod system {
    use std::mem::MaybeUninit;

    use super::{Process, Start, io};

    /// The most a process's arguments and environment can take: `kern.argmax`.
    const ARGUMENTS: usize = 1024 * 1024;

    pub(in crate::spawn) fn pids() -> io::Result<Vec<libc::pid_t>> {
        // SAFETY: The buffer holds `size` bytes.
        listed(2048, |buffer, size| unsafe {
            libc::proc_listallpids(buffer, size)
        })
    }

    /// Calls `list` with a buffer and its size in bytes until what it lists leaves room.
    pub(in crate::spawn) fn listed(
        mut capacity: usize,
        list: impl Fn(*mut libc::c_void, libc::c_int) -> libc::c_int,
    ) -> io::Result<Vec<libc::pid_t>> {
        loop {
            let size = libc::c_int::try_from(capacity * size_of::<libc::pid_t>())
                .map_err(|cause| io::Error::new(io::ErrorKind::InvalidData, cause))?;
            let mut pids: Vec<libc::pid_t> = vec![0; capacity];
            let count = list(pids.as_mut_ptr().cast(), size);
            if count <= 0 {
                return Err(io::Error::last_os_error());
            }
            if (count as usize) < capacity {
                pids.truncate(count as usize);
                return Ok(pids);
            }
            capacity *= 2;
        }
    }

    impl Process {
        /// None if no live process has the id.
        pub(in crate::spawn) fn read(pid: libc::pid_t) -> io::Result<Option<Self>> {
            let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
            let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
            // SAFETY: The buffer can hold one proc_bsdinfo. A zero arg asks
            // for live processes only. A full return initializes the buffer.
            let read = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            if read != size {
                let cause = io::Error::last_os_error();
                return match cause.raw_os_error() {
                    Some(libc::ESRCH) => Ok(None),
                    _ => Err(cause),
                };
            }
            // SAFETY: proc_pidinfo wrote the full record.
            let info = unsafe { info.assume_init() };
            let name = info.pbi_comm.iter().map(|byte| *byte as u8);
            let name: Vec<u8> = name.take_while(|byte| *byte != 0).collect();
            Ok(Some(Self {
                pid,
                parent: info.pbi_ppid as libc::pid_t,
                group: info.pbi_pgid as libc::pid_t,
                started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
                name: String::from_utf8_lossy(&name).into_owned(),
            }))
        }
    }

    impl Start {
        /// None for a process that is gone or another user's.
        pub(super) fn read(pid: libc::pid_t) -> Option<Self> {
            let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
            let mut bytes = vec![0_u8; ARGUMENTS];
            let mut size = bytes.len();
            // SAFETY: `name` has three entries, and the buffer holds `size` bytes, which the
            // call sets to how many it wrote.
            let read = unsafe {
                libc::sysctl(
                    name.as_mut_ptr(),
                    3,
                    bytes.as_mut_ptr().cast(),
                    &raw mut size,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if read == -1 {
                return None;
            }
            // The number of arguments, the program's path, a run of zeros, then the arguments
            // and the environment, each ended by a zero.
            let (count, rest) = bytes.get(..size)?.split_first_chunk::<4>()?;
            let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
            let rest = &rest[rest.iter().position(|byte| *byte == 0)?..];
            let rest = &rest[rest.iter().position(|byte| *byte != 0)?..];
            let mut parts = rest.split(|byte| *byte == 0).map(<[u8]>::to_vec);
            Some(Self {
                args: parts.by_ref().take(count).collect(),
                env: parts.take_while(|entry| !entry.is_empty()).collect(),
            })
        }
    }
}

#[cfg(target_os = "linux")]
mod system {
    use super::{Process, Start, io};
    use crate::spawn::ended;

    pub(in crate::spawn) fn pids() -> io::Result<Vec<libc::pid_t>> {
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let name = entry?.file_name();
            pids.extend(
                name.to_str()
                    .and_then(|name| name.parse::<libc::pid_t>().ok()),
            );
        }
        Ok(pids)
    }

    impl Process {
        /// None if no live process has the id.
        pub(in crate::spawn) fn read(pid: libc::pid_t) -> io::Result<Option<Self>> {
            let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
                Ok(stat) => stat,
                Err(cause) if ended(&cause) => return Ok(None),
                Err(cause) => return Err(cause),
            };
            Ok(Self::parse(pid, &String::from_utf8_lossy(&stat)))
        }

        /// The name may contain spaces or parentheses. After its last closing parenthesis come
        /// the state, the parent, the group and, 17 fields on, the start.
        fn parse(pid: libc::pid_t, stat: &str) -> Option<Self> {
            let (name, fields) = stat.rsplit_once(')')?;
            let mut fields = fields.split_whitespace();
            if matches!(fields.next()?, "Z" | "X") {
                return None;
            }
            Some(Self {
                pid,
                parent: fields.next()?.parse().ok()?,
                group: fields.next()?.parse().ok()?,
                started: fields.nth(16)?.parse().ok()?,
                name: name.split_once('(')?.1.to_owned(),
            })
        }
    }

    impl Start {
        /// None for a process that is gone or another user's.
        pub(super) fn read(pid: libc::pid_t) -> Option<Self> {
            let parts = |file: &str| -> Option<Vec<Vec<u8>>> {
                let bytes = std::fs::read(format!("/proc/{pid}/{file}")).ok()?;
                Some(bytes.split(|byte| *byte == 0).map(<[u8]>::to_vec).collect())
            };
            Some(Self {
                args: parts("cmdline")?,
                env: parts("environ")?,
            })
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) use system::listed;
pub(super) use system::pids;

#[cfg(test)]
mod tests {
    use super::super::reap_before;
    use super::*;

    /// A group's id can go to someone else's processes once the run's own have ended.
    #[test]
    fn a_group_led_by_another_process_than_first_seen_is_not_the_runs() {
        use std::os::unix::process::CommandExt;

        let mut other = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let group = other.id() as libc::pid_t;
        let now = Process::read(group).unwrap().unwrap().started;
        let mut found = Vec::new();
        for first in [Some(now), Some(now - 1), None] {
            let mut family = Family {
                mark: "launch-1:".to_owned(),
                groups: BTreeMap::from([(group, first)]),
                ..Family::default()
            };
            found.push(family.look(false).unwrap().len());
        }
        other.kill().unwrap();
        reap_before(&mut other, Instant::now() + super::super::REAP).unwrap();
        assert_eq!(found, [1, 0, 0]);
    }
}
