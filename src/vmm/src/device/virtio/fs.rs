//! virtio-fs: the shared folder as a FUSE file system the guest's kernel
//! mounts by the tag `Thufur`. The device keeps what FUSE keeps, node ids
//! and open handles, as paths below the folder, and asks the session for
//! every operation by path ([`thufur_vmm_protocol::FileRequest`]), so the
//! session's server decides what the guest may reach. Requests run one at a
//! time on the device's thread, which holds the tables while it does, so a
//! save finds none half done.
use super::{BAR_SIZE, Capabilities, Transport, identity};
use crate::{
    Result,
    device::pci::{self, Bar, Context, Identity, PciDevice, Vendor},
    snapshot,
    tree::{Saved, Section},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard, Weak},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thufur_platform::LocalStream;
use thufur_vmm_protocol::{
    self as protocol, FileEntry, FileError, FileRelay, FileReply, FileRequest, MAX_ENTRIES,
    MAX_FILE_BYTES, SharedFolder,
};

/// virtio's id for a file system device.
const ID: u16 = 26;
const TAG: &[u8] = b"Thufur";
/// The high-priority queue, which carries forgets, and one request queue.
const QUEUES: u16 = 2;
/// How long the session has to answer before the request fails.
const ANSWER: Duration = Duration::from_secs(10);
/// How long the guest keeps names and attributes: no notice reaches it
/// when the host changes them.
const VALID: Duration = Duration::from_secs(1);
const ROOT: u64 = 1;

/// FUSE's version, which every Linux with virtio-fs speaks.
const MAJOR: u32 = 7;
const MINOR: u32 = 31;

mod op {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const SYMLINK: u32 = 6;
    pub const MKNOD: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const LINK: u32 = 13;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const CREATE: u32 = 35;
    pub const DESTROY: u32 = 38;
    pub const BATCH_FORGET: u32 = 42;
    pub const FALLOCATE: u32 = 43;
    pub const RENAME2: u32 = 45;
}

/// Linux's error numbers, the same on every architecture it runs here.
mod errno {
    pub const PERM: i32 = 1;
    pub const NOENT: i32 = 2;
    pub const IO: i32 = 5;
    pub const BADF: i32 = 9;
    pub const EXIST: i32 = 17;
    pub const NOTDIR: i32 = 20;
    pub const ISDIR: i32 = 21;
    pub const INVAL: i32 = 22;
    pub const NOSPC: i32 = 28;
    pub const ROFS: i32 = 30;
    pub const NOSYS: i32 = 38;
    pub const NOTEMPTY: i32 = 39;
    pub const OPNOTSUPP: i32 = 95;
}

/// INIT flags the device takes up when the kernel offers them.
const ASYNC_READ: u32 = 1;
const ATOMIC_O_TRUNC: u32 = 1 << 3;
const BIG_WRITES: u32 = 1 << 5;
const AUTO_INVAL_DATA: u32 = 1 << 12;
const PARALLEL_DIROPS: u32 = 1 << 18;
const MAX_PAGES: u32 = 1 << 22;
const WANTED: u32 =
    ASYNC_READ | ATOMIC_O_TRUNC | BIG_WRITES | AUTO_INVAL_DATA | PARALLEL_DIROPS | MAX_PAGES;

const O_EXCL: u32 = 0o200;
const O_TRUNC: u32 = 0o1000;
const SET_SIZE: u32 = 1 << 3;
const SET_MTIME: u32 = 1 << 5;
const SET_MTIME_NOW: u32 = 1 << 8;
const RENAME_NOREPLACE: u32 = 1;

/// A node the guest's kernel knows, by the path it names and the lookups
/// the kernel has yet to forget.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Node {
    path: String,
    lookups: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Handle {
    node: u64,
    /// An open directory's entries, taken as it is first read.
    entries: Option<Vec<(String, bool)>>,
}

/// The tables FUSE keeps, saved with the machine.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Tables {
    nodes: BTreeMap<u64, Node>,
    handles: BTreeMap<u64, Handle>,
    next: u64,
    /// The transport's resets these tables belong to.
    resets: u32,
}

struct Work {
    tables: Tables,
    /// Each named node's id, from the tables.
    named: HashMap<String, u64>,
}

impl Work {
    fn new(tables: Tables) -> Self {
        let mut work = Self {
            tables,
            named: HashMap::new(),
        };
        work.index();
        work
    }

    fn index(&mut self) {
        self.tables.nodes.insert(
            ROOT,
            Node {
                path: String::new(),
                lookups: 1,
            },
        );
        self.tables.next = self.tables.next.max(ROOT + 1);
        self.named = (self.tables.nodes.iter())
            .map(|(&id, node)| (node.path.clone(), id))
            .collect();
    }

    fn path(&self, node: u64) -> Option<&str> {
        self.tables.nodes.get(&node).map(|node| node.path.as_str())
    }

    /// The id of the node at `path`, looked up once more.
    fn remember(&mut self, path: String) -> u64 {
        let id = match self.named.get(&path) {
            Some(&id) => id,
            None => {
                let id = self.tables.next;
                self.tables.next += 1;
                let node = Node {
                    path: path.clone(),
                    lookups: 0,
                };
                self.tables.nodes.insert(id, node);
                self.named.insert(path, id);
                id
            }
        };
        if let Some(node) = self.tables.nodes.get_mut(&id) {
            node.lookups += 1;
        }
        id
    }

    fn forget(&mut self, id: u64, count: u64) {
        if id == ROOT {
            return;
        }
        let Some(node) = self.tables.nodes.get_mut(&id) else {
            return;
        };
        node.lookups = node.lookups.saturating_sub(count);
        if node.lookups == 0 {
            let path = std::mem::take(&mut node.path);
            self.tables.nodes.remove(&id);
            if self.named.get(&path) == Some(&id) {
                self.named.remove(&path);
            }
        }
    }

    /// After a rename, the nodes below `from` name the same files at `to`,
    /// and what `to` named before is gone.
    fn moved(&mut self, from: &str, to: &str) {
        self.unnamed(to);
        for node in self.tables.nodes.values_mut() {
            if let Some(rest) = below(&node.path, from) {
                node.path = format!("{to}{rest}");
            }
        }
        let tables = std::mem::take(&mut self.tables);
        *self = Self::new(tables);
    }

    /// A removed path's node stays for its open handles but names nothing.
    fn unnamed(&mut self, path: &str) {
        if let Some(id) = self.named.remove(path)
            && let Some(node) = self.tables.nodes.get_mut(&id)
        {
            node.path = format!("\0{id}");
        }
    }
}

/// What follows `folder` in `path` when `path` is it or lies inside it.
fn below<'a>(path: &'a str, folder: &str) -> Option<&'a str> {
    path.strip_prefix(folder)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn join(parent: &str, name: &str) -> String {
    match parent {
        "" => name.to_owned(),
        parent => format!("{parent}/{name}"),
    }
}

/// The session's end of the device: one request at a time over a socket,
/// connected again when it is needed and was lost.
struct Client {
    path: Option<PathBuf>,
    stream: Option<LocalStream>,
    next: u32,
}

impl Client {
    /// The session's answer, or `None` without a session.
    fn ask(&mut self, request: FileRequest) -> Option<std::result::Result<FileReply, FileError>> {
        if self.stream.is_none() {
            let stream = LocalStream::connect(self.path.as_ref()?).ok()?;
            stream.set_read_timeout(Some(ANSWER)).ok()?;
            stream.set_write_timeout(Some(ANSWER)).ok()?;
            self.stream = Some(stream);
        }
        let stream = self.stream.as_ref()?;
        self.next = self.next.wrapping_add(1);
        let id = self.next;
        let answer = protocol::send(stream, &FileRelay::Request { id, request })
            .and_then(|()| protocol::receive::<FileRelay>(stream));
        match answer {
            Ok(Some(FileRelay::Answer {
                id: answered,
                answer,
            })) if answered == id => Some(answer),
            // A late or lost answer leaves the stream out of step.
            _ => {
                self.stream = None;
                None
            }
        }
    }
}

pub struct VirtioFs {
    transport: Transport,
    work: Mutex<(Work, Client)>,
    wake: Mutex<bool>,
    woken: Condvar,
}

impl VirtioFs {
    fn lock(&self) -> MutexGuard<'_, (Work, Client)> {
        self.work.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn notify(&self) {
        *self.wake.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.woken.notify_one();
    }

    /// Serves the queues while the device exists.
    fn run(this: &Weak<Self>) {
        loop {
            let Some(device) = this.upgrade() else {
                return;
            };
            for queue in 0..QUEUES {
                device.serve(queue);
            }
            let wake = device.wake.lock().unwrap_or_else(|p| p.into_inner());
            let (mut wake, _) = device
                .woken
                .wait_timeout_while(wake, Duration::from_secs(1), |wake| !*wake)
                .unwrap_or_else(|p| p.into_inner());
            *wake = false;
        }
    }

    fn serve(&self, queue: u16) {
        loop {
            let mut guard = self.lock();
            let (work, client) = &mut *guard;
            let Some(chain) = self.transport.pop(queue) else {
                return;
            };
            if work.tables.resets != chain.resets {
                *work = Work::new(Tables {
                    resets: chain.resets,
                    ..Tables::default()
                });
            }
            let dma = self.transport.dma();
            let reply = chain
                .read(dma)
                .and_then(|request| handle(work, client, &request, chain.room()));
            let written = reply.map_or(0, |reply| chain.write(dma, &reply));
            self.transport.push(queue, &chain, written);
        }
    }
}

/// A request's fixed fields and the bytes after them.
struct Request<'a> {
    opcode: u32,
    unique: u64,
    node: u64,
    uid: u32,
    gid: u32,
    body: &'a [u8],
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// The NUL-terminated names after `at`.
fn names(bytes: &[u8], at: usize) -> Option<Vec<&str>> {
    let names = bytes.get(at..)?.split(|&b| b == 0);
    let names: Vec<&str> = names
        .filter(|n| !n.is_empty())
        .map(str::from_utf8)
        .collect::<std::result::Result<_, _>>()
        .ok()?;
    names
        .iter()
        .all(|name| *name != "." && *name != ".." && !name.contains('/'))
        .then_some(names)
}

/// A reply's bytes: its header, then `payload`, or an error alone.
fn reply(unique: u64, result: std::result::Result<Vec<u8>, i32>) -> Vec<u8> {
    let (error, payload) = match result {
        Ok(payload) => (0, payload),
        Err(errno) => (-errno, Vec::new()),
    };
    let mut bytes = Vec::with_capacity(16 + payload.len());
    bytes.extend(((16 + payload.len()) as u32).to_le_bytes());
    bytes.extend(error.to_le_bytes());
    bytes.extend(unique.to_le_bytes());
    bytes.extend(payload);
    bytes
}

fn errno(error: FileError) -> i32 {
    match error {
        FileError::NotFound => errno::NOENT,
        FileError::Exists => errno::EXIST,
        FileError::ReadOnly => errno::ROFS,
        FileError::NotEmpty => errno::NOTEMPTY,
        FileError::NotDirectory => errno::NOTDIR,
        FileError::IsDirectory => errno::ISDIR,
        FileError::Invalid => errno::INVAL,
        FileError::NoSpace => errno::NOSPC,
        FileError::Failed => errno::IO,
    }
}

type Reply = std::result::Result<Vec<u8>, i32>;

/// Asks the session; without one, the folder holds nothing.
fn ask(client: &mut Client, request: FileRequest) -> std::result::Result<FileReply, i32> {
    match client.ask(request) {
        Some(answer) => answer.map_err(errno),
        None => Err(errno::NOENT),
    }
}

/// The attribute structure of `entry` at `node`, owned by the caller.
fn attributes(node: u64, entry: &FileEntry, request: &Request) -> Vec<u8> {
    let (kind, links) = match entry.directory {
        true => (0o040000, 2),
        false => (0o100000, 1),
    };
    let (seconds, nanos) = (
        entry.modified / 1_000_000_000,
        (entry.modified % 1_000_000_000) as u32,
    );
    let mut bytes = Vec::with_capacity(88);
    for value in [
        node,
        entry.size,
        entry.size.div_ceil(512),
        seconds,
        seconds,
        seconds,
    ] {
        bytes.extend(value.to_le_bytes());
    }
    for value in [
        nanos,
        nanos,
        nanos,
        kind | u32::from(entry.mode & 0o7777),
        links,
        request.uid,
        request.gid,
        0,
        4096,
        0,
    ] {
        bytes.extend(value.to_le_bytes());
    }
    bytes
}

/// The folder's top, which lists the items and takes no writes.
fn root() -> FileEntry {
    FileEntry {
        name: String::new(),
        directory: true,
        size: 0,
        modified: 0,
        mode: 0o555,
    }
}

fn valid() -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[..8].copy_from_slice(&VALID.as_secs().to_le_bytes());
    bytes
}

/// An entry reply for `entry` as node `node`.
fn entry_out(node: u64, entry: &FileEntry, request: &Request) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(128);
    bytes.extend(node.to_le_bytes());
    bytes.extend(0u64.to_le_bytes());
    let valid = valid();
    bytes.extend(&valid[..8]);
    bytes.extend(&valid[..8]);
    bytes.extend([0; 8]);
    bytes.extend(attributes(node, entry, request));
    bytes
}

fn attr_out(node: u64, entry: &FileEntry, request: &Request) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(104);
    bytes.extend(&valid()[..8]);
    bytes.extend([0; 8]);
    bytes.extend(attributes(node, entry, request));
    bytes
}

fn open_out(handle: u64) -> Vec<u8> {
    let mut bytes = handle.to_le_bytes().to_vec();
    bytes.extend([0; 8]);
    bytes
}

fn stat(work: &Work, client: &mut Client, node: u64) -> std::result::Result<FileEntry, i32> {
    let path = work.path(node).ok_or(errno::NOENT)?;
    if path.is_empty() {
        return Ok(root());
    }
    if path.starts_with('\0') {
        return Err(errno::NOENT);
    }
    match ask(client, FileRequest::Stat(path.to_owned()))? {
        FileReply::Entry(entry) => Ok(entry),
        _ => Err(errno::IO),
    }
}

/// Looks up `path` and names it to the guest.
fn found(work: &mut Work, client: &mut Client, path: String, request: &Request) -> Reply {
    let entry = match ask(client, FileRequest::Stat(path.clone()))? {
        FileReply::Entry(entry) => entry,
        _ => return Err(errno::IO),
    };
    let node = work.remember(path);
    Ok(entry_out(node, &entry, request))
}

fn child(work: &Work, node: u64, name: &str) -> std::result::Result<String, i32> {
    let parent = work.path(node).ok_or(errno::NOENT)?;
    if parent.starts_with('\0') {
        return Err(errno::NOENT);
    }
    Ok(join(parent, name))
}

fn done(answer: std::result::Result<FileReply, i32>) -> Reply {
    answer.map(|_| Vec::new())
}

/// Answers one request; `None` for one that takes no reply.
fn handle(work: &mut Work, client: &mut Client, bytes: &[u8], room: usize) -> Option<Vec<u8>> {
    let request = Request {
        opcode: u32_at(bytes, 4)?,
        unique: u64_at(bytes, 8)?,
        node: u64_at(bytes, 16)?,
        uid: u32_at(bytes, 24)?,
        gid: u32_at(bytes, 28)?,
        body: bytes.get(40..u32_at(bytes, 0)? as usize)?,
    };
    let body = request.body;
    match request.opcode {
        op::FORGET => work.forget(request.node, u64_at(body, 0)?),
        op::BATCH_FORGET => {
            let count = u32_at(body, 0)? as usize;
            for index in 0..count {
                let at = 8 + index * 16;
                work.forget(u64_at(body, at)?, u64_at(body, at + 8)?);
            }
        }
        _ => {
            let result = answer(work, client, &request, room).unwrap_or(Err(errno::INVAL));
            return Some(reply(request.unique, result));
        }
    }
    None
}

/// The reply to a request that takes one; `None` for a malformed one.
fn answer(work: &mut Work, client: &mut Client, request: &Request, room: usize) -> Option<Reply> {
    let body = request.body;
    Some(match request.opcode {
        op::INIT => {
            let readahead = u32_at(body, 8)?;
            let flags = u32_at(body, 12)? & WANTED;
            let mut out = Vec::with_capacity(64);
            for value in [MAJOR, MINOR, readahead, flags] {
                out.extend(value.to_le_bytes());
            }
            out.extend(16u16.to_le_bytes());
            out.extend(12u16.to_le_bytes());
            out.extend(MAX_FILE_BYTES.to_le_bytes());
            out.extend(1u32.to_le_bytes());
            out.extend(((MAX_FILE_BYTES / 4096) as u16).to_le_bytes());
            out.resize(64, 0);
            Ok(out)
        }
        op::DESTROY => {
            *work = Work::new(Tables {
                resets: work.tables.resets,
                ..Tables::default()
            });
            Ok(Vec::new())
        }
        op::LOOKUP => {
            let name = *names(body, 0)?.first()?;
            match child(work, request.node, name) {
                Ok(path) => found(work, client, path, request),
                Err(error) => Err(error),
            }
        }
        op::GETATTR => {
            stat(work, client, request.node).map(|entry| attr_out(request.node, &entry, request))
        }
        op::SETATTR => setattr(work, client, request),
        op::OPEN => {
            let flags = u32_at(body, 0)?;
            let opened = match work.path(request.node) {
                Some(path) if flags & O_TRUNC != 0 => {
                    let resize = FileRequest::Resize {
                        path: path.to_owned(),
                        size: 0,
                    };
                    ask(client, resize).map(|_| ())
                }
                Some(_) => Ok(()),
                None => Err(errno::NOENT),
            };
            opened.map(|()| open_out(open(work, request.node)))
        }
        op::OPENDIR => match work.path(request.node) {
            Some(_) => Ok(open_out(open(work, request.node))),
            None => Err(errno::NOENT),
        },
        op::READ => {
            let (handle, offset, size) = (u64_at(body, 0)?, u64_at(body, 8)?, u32_at(body, 16)?);
            match handle_path(work, handle) {
                Ok(path) => {
                    let read = FileRequest::Read {
                        path,
                        offset,
                        length: size.min(MAX_FILE_BYTES),
                    };
                    match ask(client, read) {
                        Ok(FileReply::Bytes(bytes)) => Ok(bytes),
                        Ok(_) => Err(errno::IO),
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            }
        }
        op::WRITE => {
            let (handle, offset, size) = (u64_at(body, 0)?, u64_at(body, 8)?, u32_at(body, 16)?);
            let data = body.get(40..40 + size as usize)?;
            match handle_path(work, handle) {
                Ok(path) => {
                    let write = FileRequest::Write {
                        path,
                        offset,
                        bytes: data.to_vec(),
                    };
                    ask(client, write).map(|_| {
                        let mut out = size.to_le_bytes().to_vec();
                        out.extend([0; 4]);
                        out
                    })
                }
                Err(error) => Err(error),
            }
        }
        op::READDIR => readdir(work, client, request, room),
        op::RELEASE | op::RELEASEDIR => {
            work.tables.handles.remove(&u64_at(body, 0)?);
            Ok(Vec::new())
        }
        op::FLUSH | op::FSYNCDIR => Ok(Vec::new()),
        op::FSYNC => match handle_path(work, u64_at(body, 0)?) {
            Ok(path) => done(ask(client, FileRequest::Sync(path))),
            Err(error) => Err(error),
        },
        op::CREATE => {
            let flags = u32_at(body, 0)?;
            let name = *names(body, 16)?.first()?;
            match child(work, request.node, name) {
                Ok(path) => {
                    let create = FileRequest::Create {
                        path: path.clone(),
                        exclusive: flags & O_EXCL != 0,
                    };
                    match ask(client, create) {
                        Ok(_) if flags & O_TRUNC != 0 => {
                            let resize = FileRequest::Resize {
                                path: path.clone(),
                                size: 0,
                            };
                            ask(client, resize).map(|_| ())
                        }
                        Ok(_) => Ok(()),
                        Err(error) => Err(error),
                    }
                    .and_then(|()| found(work, client, path, request))
                    .map(|mut out| {
                        let node = u64_at(&out, 0).unwrap_or_default();
                        out.extend(open_out(open(work, node)));
                        out
                    })
                }
                Err(error) => Err(error),
            }
        }
        op::MKDIR => {
            let name = *names(body, 8)?.first()?;
            match child(work, request.node, name) {
                Ok(path) => ask(client, FileRequest::MakeDirectory(path.clone()))
                    .and_then(|_| found(work, client, path, request)),
                Err(error) => Err(error),
            }
        }
        op::UNLINK | op::RMDIR => {
            let name = *names(body, 0)?.first()?;
            match child(work, request.node, name) {
                Ok(path) => {
                    let remove = match request.opcode {
                        op::UNLINK => FileRequest::Remove(path.clone()),
                        _ => FileRequest::RemoveDirectory(path.clone()),
                    };
                    let removed = done(ask(client, remove));
                    if removed.is_ok() {
                        work.unnamed(&path);
                    }
                    removed
                }
                Err(error) => Err(error),
            }
        }
        op::RENAME | op::RENAME2 => {
            let (flags, at) = match request.opcode {
                op::RENAME => (0, 8),
                _ => (u32_at(body, 8)?, 16),
            };
            let names = names(body, at)?;
            let (from, to) = (*names.first()?, *names.get(1)?);
            rename(work, client, request, u64_at(body, 0)?, (from, to), flags)
        }
        op::STATFS => {
            let path = work.path(request.node).unwrap_or_default().to_owned();
            let usage = match ask(client, FileRequest::Usage(path)) {
                Ok(FileReply::Usage(usage)) => usage,
                _ => protocol::FileUsage {
                    blocks: 0,
                    free: 0,
                    available: 0,
                    block_size: 4096,
                },
            };
            let mut out = Vec::with_capacity(80);
            for value in [usage.blocks, usage.free, usage.available, 0, 0] {
                out.extend(value.to_le_bytes());
            }
            for value in [usage.block_size, 255, usage.block_size] {
                out.extend(value.to_le_bytes());
            }
            out.resize(80, 0);
            Ok(out)
        }
        op::SYMLINK | op::LINK | op::MKNOD => Err(errno::PERM),
        op::READLINK => Err(errno::INVAL),
        op::FALLOCATE => Err(errno::OPNOTSUPP),
        _ => Err(errno::NOSYS),
    })
}

fn open(work: &mut Work, node: u64) -> u64 {
    let handle = work.tables.next;
    work.tables.next += 1;
    work.tables.handles.insert(
        handle,
        Handle {
            node,
            entries: None,
        },
    );
    handle
}

fn handle_path(work: &Work, handle: u64) -> std::result::Result<String, i32> {
    let handle = work.tables.handles.get(&handle).ok_or(errno::BADF)?;
    match work.path(handle.node) {
        Some(path) if !path.starts_with('\0') => Ok(path.to_owned()),
        _ => Err(errno::NOENT),
    }
}

fn setattr(work: &mut Work, client: &mut Client, request: &Request) -> Reply {
    let body = request.body;
    let (Some(valid), Some(size), Some(mtime), Some(mtime_nanos)) = (
        u32_at(body, 0),
        u64_at(body, 16),
        u64_at(body, 40),
        u32_at(body, 60),
    ) else {
        return Err(errno::INVAL);
    };
    let path = match work.path(request.node) {
        Some(path) if !path.is_empty() && !path.starts_with('\0') => path.to_owned(),
        Some(_) => return Err(errno::PERM),
        None => return Err(errno::NOENT),
    };
    if valid & SET_SIZE != 0 {
        let resize = FileRequest::Resize {
            path: path.clone(),
            size,
        };
        ask(client, resize)?;
    }
    let modified = match (valid & SET_MTIME != 0, valid & SET_MTIME_NOW != 0) {
        (_, true) => Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos() as u64),
        ),
        (true, false) => Some(mtime * 1_000_000_000 + u64::from(mtime_nanos)),
        _ => None,
    };
    if let Some(modified) = modified {
        let touch = FileRequest::Touch {
            path: path.clone(),
            modified,
        };
        ask(client, touch)?;
    }
    // Owners and modes stay the host's, and a program setting them goes on.
    stat(work, client, request.node).map(|entry| attr_out(request.node, &entry, request))
}

fn rename(
    work: &mut Work,
    client: &mut Client,
    request: &Request,
    new_parent: u64,
    (from, to): (&str, &str),
    flags: u32,
) -> Reply {
    if flags & !RENAME_NOREPLACE != 0 {
        return Err(errno::INVAL);
    }
    let from = child(work, request.node, from)?;
    let to = child(work, new_parent, to)?;
    let rename = FileRequest::Rename {
        from: from.clone(),
        to: to.clone(),
        replace: flags & RENAME_NOREPLACE == 0,
    };
    ask(client, rename)?;
    work.moved(&from, &to);
    Ok(Vec::new())
}

/// A directory's entries from `offset`, as many as fit `size` and the
/// chain's room, each `offset` the next one's position.
fn readdir(work: &mut Work, client: &mut Client, request: &Request, room: usize) -> Reply {
    let body = request.body;
    let (Some(handle), Some(offset), Some(size)) =
        (u64_at(body, 0), u64_at(body, 8), u32_at(body, 16))
    else {
        return Err(errno::INVAL);
    };
    let path = handle_path(work, handle)?;

    if work
        .tables
        .handles
        .get(&handle)
        .is_some_and(|open| open.entries.is_none())
    {
        let mut entries = vec![(".".to_owned(), true), ("..".to_owned(), true)];
        let mut from = 0;
        loop {
            let list = FileRequest::List {
                path: path.clone(),
                from,
            };
            match ask(client, list) {
                Ok(FileReply::Entries {
                    entries: page,
                    more,
                }) => {
                    from += page.len() as u32;
                    entries.extend(page.into_iter().map(|entry| (entry.name, entry.directory)));
                    if !more || from as usize >= MAX_ENTRIES * 1024 {
                        break;
                    }
                }
                // A folder with no session lists nothing.
                Err(errno::NOENT) if path.is_empty() => break,
                Ok(_) => return Err(errno::IO),
                Err(error) => return Err(error),
            }
        }
        if let Some(open) = work.tables.handles.get_mut(&handle) {
            open.entries = Some(entries);
        }
    }
    let entries = work
        .tables
        .handles
        .get(&handle)
        .and_then(|open| open.entries.as_ref())
        .ok_or(errno::BADF)?;
    let limit = (size as usize).min(room.saturating_sub(16));
    let mut out = Vec::new();
    for (index, (name, directory)) in entries.iter().enumerate().skip(offset as usize) {
        let length = 24 + name.len().next_multiple_of(8);
        if out.len() + length > limit {
            break;
        }
        // The inode a listing gives only labels the entry; lookups name it.
        out.extend((index as u64 + 2).to_le_bytes());
        out.extend((index as u64 + 1).to_le_bytes());
        out.extend((name.len() as u32).to_le_bytes());
        out.extend(if *directory { 4u32 } else { 8u32 }.to_le_bytes());
        out.extend(name.as_bytes());
        out.resize(out.len().next_multiple_of(8), 0);
    }
    Ok(out)
}

/// The fixed fields of the device's configuration: its tag, then its one
/// request queue.
fn config() -> Vec<u8> {
    let mut bytes = vec![0; 36];
    bytes[..TAG.len()].copy_from_slice(TAG);
    bytes.extend(u32::from(QUEUES - 1).to_le_bytes());
    bytes
}

impl PciDevice for VirtioFs {
    type Options = SharedFolder;
    // Mass storage, other.
    const IDENTITY: Identity = identity(ID, 0x01_80_00);
    const CAPABILITIES: bool = true;

    fn build(context: Context, options: SharedFolder) -> Result<Arc<Self>> {
        let device = Arc::new_cyclic(|this: &Weak<Self>| {
            let notified = this.clone();
            let notified = Box::new(move |_| {
                if let Some(device) = notified.upgrade() {
                    device.notify();
                }
            });
            let transport =
                Transport::new(context.dma, context.link, 0, QUEUES, config(), notified);
            let client = Client {
                path: options.session,
                stream: None,
                next: 0,
            };
            Self {
                transport,
                work: Mutex::new((Work::new(Tables::default()), client)),
                wake: Mutex::new(false),
                woken: Condvar::new(),
            }
        });
        let this = Arc::downgrade(&device);
        thread::Builder::new()
            .name("virtio-fs".into())
            .spawn(move || VirtioFs::run(&this))
            .map_err(|e| crate::Error::Config(format!("starting the shared folder: {e}")))?;
        Ok(device)
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        Some(Arc::new(Capabilities))
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([(
            0,
            Bar::Memory64(BAR_SIZE),
            Arc::new(Registers(Arc::clone(self))),
        )])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Saving(Arc::clone(self)))
    }
}

struct Registers(Arc<VirtioFs>);

impl crate::bus::Device for Registers {
    fn read(&self, offset: u64, data: &mut [u8]) {
        crate::bus::Device::read(&self.0.transport, offset, data);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        crate::bus::Device::write(&self.0.transport, offset, data);
    }
}

/// The device's section: the transport and the tables, saved while the
/// device's thread waits between requests.
struct Saving(Arc<VirtioFs>);

impl Section for Saving {
    fn save(&self) -> Result<Saved<'_>> {
        let work = self.0.lock();
        let state = (self.0.transport.save(), &work.0.tables);
        Ok(Saved {
            state: snapshot::encode(&state)?,
            memory: Vec::new(),
            hold: Some(Box::new(work)),
        })
    }

    fn restore(
        &self,
        state: &[u8],
        _: &mut dyn FnMut(&crate::memory::Memory) -> Result<()>,
    ) -> Result<()> {
        let (transport, tables): (super::State, Tables) = snapshot::decode(state)?;
        let mut work = self.0.lock();
        self.0.transport.restore(transport);
        work.0 = Work::new(tables);
        work.1.stream = None;
        drop(work);
        self.0.notify();
        Ok(())
    }
}
