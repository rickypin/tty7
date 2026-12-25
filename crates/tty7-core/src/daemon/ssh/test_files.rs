//! The files behind [`super::test_support::Subsystem::Files`]: an SFTP server
//! over a tree in memory, answering as OpenSSH's does where the two could
//! differ. In memory because what the tests are after (owners, groups, a
//! server without `posix-rename@openssh.com`, a rename that fails partway) is
//! not something a test can arrange on the disk it runs on.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh_sftp::protocol::{
    Attrs, Data, ExtendedReply, File, FileAttributes, Handle, Name, OpenFlags, Packet, Status,
    StatusCode, Version,
};

const DIR: u32 = 0o040000;
const REG: u32 = 0o100000;
const LNK: u32 = 0o120000;
const FIFO: u32 = 0o010000;
const FMT: u32 = 0o170000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Node {
    /// Type and permission bits.
    pub(crate) mode: u32,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    /// A file's contents, or the text of a link.
    pub(crate) data: Vec<u8>,
}

impl Node {
    fn is(&self, kind: u32) -> bool {
        self.mode & FMT == kind
    }
}

/// Something open on the server.
enum Opened {
    File(u64),
    Dir { path: String, listed: bool },
}

/// What a script does with a request instead of letting it through.
pub(crate) enum Answer {
    Refuse(StatusCode),
    /// No answer at all, and none to anything after it.
    Silence,
    /// Nothing until the test says so, and then everything that was asked
    /// meanwhile.
    Until(tokio::sync::oneshot::Receiver<()>),
    /// Done at once, and answered only after this long, as is anything after
    /// it.
    Late(Duration),
}

type Script = Box<dyn FnMut(&str, &mut Tree) -> Option<Answer> + Send>;

pub(crate) struct Tree {
    /// By inode, so that an open file stays the same file through a rename.
    nodes: HashMap<u64, Node>,
    names: BTreeMap<String, u64>,
    next: u64,
    /// The login's uid and its groups, the first of them its own.
    pub(crate) uid: u32,
    pub(crate) gids: Vec<u32>,
    pub(crate) posix_rename: bool,
    /// On for a server whose plain rename goes over a file that is there, as
    /// that of Go's `pkg/sftp` did for long.
    pub(crate) rename_replaces: bool,
    /// Off for a server that makes a folder and whose word that it did goes
    /// astray. What it is asked after that it answers.
    pub(crate) answers_mkdir: bool,
    /// Off for a server that creates files as it pleases, whatever mode an
    /// open asks for.
    pub(crate) honors_open_mode: bool,
    /// Off for a server with no modes to set.
    pub(crate) can_chmod: bool,
    /// Off for a server that leaves modes, and with them types, out of what it
    /// says about a file.
    pub(crate) tells_modes: bool,
    /// For OpenSSH on Windows. It has access lists, which a new file gets from
    /// its folder (here one that lets others read) and an upload cannot set;
    /// a chmod only turns read-only on and off, and what is read-only is not
    /// deleted. A path's mode says what the list gives others, an open file's
    /// is one of two and says nothing of it.
    pub(crate) windows: bool,
    /// Every request, in order: its name and the paths it was about.
    pub(crate) requests: Vec<String>,
    /// The states a temporary upload file has been in, contents and all, as
    /// seen after each request.
    pub(crate) temps: Vec<Node>,
    /// By handle.
    opened: BTreeMap<u32, Opened>,
    /// How many handles there can be at a time, for a server that says so.
    pub(crate) max_open_handles: Option<u64>,
}

impl Tree {
    fn attrs(&self, node: &Node) -> FileAttributes {
        let mut attrs = FileAttributes::empty();
        attrs.size = Some(node.data.len() as u64);
        attrs.uid = Some(node.uid);
        attrs.gid = Some(node.gid);
        attrs.permissions = self.tells_modes.then_some(node.mode);
        attrs
    }

    /// The lowest number that is free, as with OpenSSH: that of a file closed
    /// a moment ago goes out again with the next one opened.
    fn hand_out(&mut self, opened: Opened) -> Result<String, StatusCode> {
        if let Some(max) = self.max_open_handles
            && self.opened.len() as u64 >= max
        {
            return Err(StatusCode::Failure);
        }
        let handle = (0..).find(|n| !self.opened.contains_key(n)).unwrap();
        self.opened.insert(handle, opened);
        Ok(handle.to_string())
    }

    fn opened_file(&self, handle: &str) -> Result<u64, StatusCode> {
        match self.opened.get(&handle.parse().unwrap()) {
            Some(Opened::File(node)) => Ok(*node),
            _ => Err(StatusCode::Failure),
        }
    }

    fn put(&mut self, path: &str, node: Node) {
        self.next += 1;
        self.nodes.insert(self.next, node);
        self.names.insert(path.to_string(), self.next);
    }

    fn resolve(&self, path: &str, follow_last: bool) -> Result<String, StatusCode> {
        let mut todo: Vec<String> = path.split('/').rev().map(str::to_string).collect();
        let mut at = String::new();
        let mut hops = 0;
        while let Some(part) = todo.pop() {
            match part.as_str() {
                "" | "." => continue,
                ".." => {
                    at.truncate(at.rfind('/').unwrap_or(0));
                    continue;
                }
                _ => {}
            }
            let next = format!("{at}/{part}");
            let last = todo.iter().all(|part| part.is_empty());
            match self.names.get(&next).map(|id| &self.nodes[id]) {
                Some(link) if link.is(LNK) && (follow_last || !last) => {
                    hops += 1;
                    if hops > 40 {
                        // What OpenSSH makes of ELOOP.
                        return Err(StatusCode::NoSuchFile);
                    }
                    let text = String::from_utf8(link.data.clone()).unwrap();
                    if text.starts_with('/') {
                        at.clear();
                    }
                    todo.extend(text.split('/').rev().map(str::to_string));
                }
                Some(node) if !last && !node.is(DIR) => return Err(StatusCode::NoSuchFile),
                None if !last => return Err(StatusCode::NoSuchFile),
                _ => at = next,
            }
        }
        Ok(at)
    }

    fn id(&self, path: &str, follow: bool) -> Result<u64, StatusCode> {
        let path = self.resolve(path, follow)?;
        self.names.get(&path).copied().ok_or(StatusCode::NoSuchFile)
    }

    fn node(&mut self, path: &str, follow: bool) -> Result<&mut Node, StatusCode> {
        let id = self.id(path, follow)?;
        Ok(self.nodes.get_mut(&id).unwrap())
    }

    /// The path a new name goes in at, which its folder has to exist for.
    fn slot(&self, path: &str) -> Result<String, StatusCode> {
        self.resolve(path, false)
    }

    pub(crate) fn chmod(&mut self, path: &str, mode: u32) {
        let node = self.node(path, true).unwrap();
        node.mode = node.mode & FMT | mode;
    }

    pub(crate) fn unlink(&mut self, path: &str) {
        let path = self.resolve(path, false).unwrap();
        self.names.remove(&path);
    }

    pub(crate) fn add_link(&mut self, path: &str, text: &str) {
        self.put(
            path,
            Node {
                mode: LNK | 0o777,
                uid: ME.0,
                gid: ME.1,
                data: text.into(),
            },
        );
    }

    pub(crate) fn add_file(&mut self, path: &str, mode: u32, (uid, gid): (u32, u32), data: &str) {
        self.put(
            path,
            Node {
                mode: REG | mode,
                uid,
                gid,
                data: data.into(),
            },
        );
    }

    pub(crate) fn add_dir(&mut self, path: &str, (uid, gid): (u32, u32)) {
        self.put(
            path,
            Node {
                mode: DIR | 0o755,
                uid,
                gid,
                data: Vec::new(),
            },
        );
    }

    fn setstat(&mut self, id: u64, attrs: FileAttributes) -> Result<(), StatusCode> {
        let (uid, gids, can_chmod) = (self.uid, self.gids.clone(), self.can_chmod);
        let node = self.nodes.get_mut(&id).unwrap();
        if self.windows {
            if let Some(mode) = attrs.permissions {
                node.mode = node.mode & !0o200 | mode & 0o200;
            }
            return match attrs.uid.or(attrs.gid) {
                Some(_) => Err(StatusCode::OpUnsupported),
                None => Ok(()),
            };
        }
        if let Some(mode) = attrs.permissions {
            if !can_chmod {
                return Err(StatusCode::OpUnsupported);
            }
            if uid != 0 && uid != node.uid {
                return Err(StatusCode::PermissionDenied);
            }
            node.mode = node.mode & FMT | mode & 0o7777;
            if uid != 0 && !gids.contains(&node.gid) {
                node.mode &= !0o2000;
            }
        }
        if let (Some(to_uid), Some(to_gid)) = (attrs.uid, attrs.gid) {
            let allowed = uid == 0
                || (uid == node.uid
                    && to_uid == node.uid
                    && (to_gid == node.gid || gids.contains(&to_gid)));
            if !allowed {
                return Err(StatusCode::PermissionDenied);
            }
            (node.uid, node.gid) = (to_uid, to_gid);
            node.mode &= !0o6000;
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str, over: bool) -> Result<(), StatusCode> {
        let id = self.id(from, false)?;
        let to = self.slot(to)?;
        if let Some(there) = self.names.get(&to)
            && (!over || self.nodes[there].is(DIR))
        {
            return Err(StatusCode::Failure);
        }
        let from = self.resolve(from, false)?;
        self.names.remove(&from);
        self.names.insert(to, id);
        Ok(())
    }
}

/// The tree, shared between the test and the server.
#[derive(Clone)]
pub(crate) struct RemoteFiles {
    tree: Arc<Mutex<Tree>>,
    script: Arc<Mutex<Option<Script>>>,
}

/// The login the tests upload as, and its own group.
pub(crate) const ME: (u32, u32) = (1000, 1000);

impl RemoteFiles {
    /// A server like OpenSSH's, holding an empty `/srv`.
    pub(crate) fn new() -> Self {
        let mut tree = Tree {
            nodes: HashMap::new(),
            names: BTreeMap::new(),
            next: 0,
            uid: ME.0,
            gids: vec![ME.1],
            posix_rename: true,
            rename_replaces: false,
            answers_mkdir: true,
            honors_open_mode: true,
            can_chmod: true,
            tells_modes: true,
            windows: false,
            requests: Vec::new(),
            temps: Vec::new(),
            opened: BTreeMap::new(),
            max_open_handles: None,
        };
        let dir = Node {
            mode: DIR | 0o755,
            uid: ME.0,
            gid: ME.1,
            data: Vec::new(),
        };
        tree.put("", dir.clone());
        tree.put("/srv", dir);
        Self {
            tree: Arc::new(Mutex::new(tree)),
            script: Arc::new(Mutex::new(None)),
        }
    }

    /// Another program serving the same files, which `on_request` of this one
    /// says nothing about.
    pub(crate) fn another_server(&self) -> Self {
        Self {
            tree: Arc::clone(&self.tree),
            script: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn tree(&self) -> std::sync::MutexGuard<'_, Tree> {
        self.tree.lock().unwrap()
    }

    /// Runs `script` on every request before the server does.
    pub(crate) fn on_request(
        &self,
        script: impl FnMut(&str, &mut Tree) -> Option<Answer> + Send + 'static,
    ) {
        *self.script.lock().unwrap() = Some(Box::new(script));
    }

    pub(crate) fn file(&self, path: &str, mode: u32, owner: (u32, u32), data: &str) {
        self.tree().add_file(path, mode, owner, data);
    }

    pub(crate) fn dir(&self, path: &str) {
        self.tree().add_dir(path, ME);
    }

    pub(crate) fn link(&self, path: &str, text: &str) {
        self.tree().add_link(path, text);
    }

    pub(crate) fn pipe(&self, path: &str) {
        self.tree().put(
            path,
            Node {
                mode: FIFO | 0o644,
                uid: ME.0,
                gid: ME.1,
                data: Vec::new(),
            },
        );
    }

    /// What is at `path` itself, a link not followed.
    pub(crate) fn at(&self, path: &str) -> Option<Node> {
        self.tree().node(path, false).ok().cloned()
    }

    pub(crate) fn text(&self, path: &str) -> String {
        let node = self.at(path).unwrap_or_else(|| panic!("nothing at {path}"));
        String::from_utf8(node.data).unwrap()
    }

    /// Permission bits, without the type.
    pub(crate) fn mode(&self, path: &str) -> u32 {
        self.at(path)
            .unwrap_or_else(|| panic!("nothing at {path}"))
            .mode
            & 0o7777
    }

    /// Everything under `/srv`, by path.
    pub(crate) fn names(&self) -> Vec<String> {
        self.tree()
            .names
            .keys()
            .filter(|name| name.starts_with("/srv/"))
            .cloned()
            .collect()
    }

    /// How many files and folders are open.
    pub(crate) fn open_handles(&self) -> usize {
        self.tree().opened.len()
    }

    pub(crate) fn requests(&self, name: &str) -> usize {
        self.tree()
            .requests
            .iter()
            .filter(|request| request.split(' ').next() == Some(name))
            .count()
    }

    async fn serve<T>(
        &self,
        request: String,
        run: impl FnOnce(&mut Tree) -> Result<T, StatusCode>,
    ) -> Result<T, StatusCode> {
        let answer = {
            let mut tree = self.tree();
            tree.requests.push(request.clone());
            match self.script.lock().unwrap().as_mut() {
                Some(script) => script(&request, &mut tree),
                None => None,
            }
        };
        let late = match answer {
            Some(Answer::Refuse(code)) => return Err(code),
            Some(Answer::Silence) => std::future::pending().await,
            Some(Answer::Until(told)) => match told.await {
                Ok(()) => None,
                Err(_) => std::future::pending().await,
            },
            Some(Answer::Late(late)) => Some(late),
            None => None,
        };
        let result = {
            let mut tree = self.tree();
            let result = run(&mut tree);
            let temps: Vec<Node> = tree
                .names
                .iter()
                .filter(|(name, _)| name.contains(".tty7-upload-"))
                .map(|(_, id)| tree.nodes[id].clone())
                .collect();
            tree.temps.extend(temps);
            result
        };
        if let Some(late) = late {
            tokio::time::sleep(late).await;
        }
        result
    }
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".into(),
        language_tag: "en-US".into(),
    }
}

impl russh_sftp::server::Handler for RemoteFiles {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, StatusCode> {
        let mut version = Version::new();
        let mut declare = |name: &str, value: &str| {
            version.extensions.insert(name.into(), value.into());
        };
        declare("fstatvfs@openssh.com", "2");
        declare("lsetstat@openssh.com", "1");
        if self.tree().posix_rename {
            declare("posix-rename@openssh.com", "1");
        }
        if self.tree().max_open_handles.is_some() {
            declare("limits@openssh.com", "1");
        }
        Ok(version)
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        self.serve(format!("open {filename}"), |tree| {
            let path = tree.resolve(&filename, true)?;
            if let Some(there) = tree.names.get(&path).copied() {
                if pflags.contains(OpenFlags::EXCLUDE) || tree.nodes[&there].is(DIR) {
                    return Err(StatusCode::Failure);
                }
                if pflags.contains(OpenFlags::TRUNCATE) {
                    tree.nodes.get_mut(&there).unwrap().data.clear();
                }
            } else {
                if !pflags.contains(OpenFlags::CREATE) {
                    return Err(StatusCode::NoSuchFile);
                }
                let asked = attrs.permissions.filter(|_| tree.honors_open_mode);
                let mode = match tree.windows {
                    true => 0o604,
                    false => asked.unwrap_or(0o666) & 0o7777 & !0o022,
                };
                let owner = (tree.uid, tree.gids[0]);
                tree.add_file(&path, mode, owner, "");
            }
            let handle = tree.hand_out(Opened::File(tree.names[&path]))?;
            Ok(Handle { id, handle })
        })
        .await
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, StatusCode> {
        self.serve(format!("close {handle}"), |tree| {
            match tree.opened.remove(&handle.parse().unwrap()) {
                Some(_) => Ok(ok(id)),
                None => Err(StatusCode::NoSuchFile),
            }
        })
        .await
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        self.serve(format!("write {handle}"), |tree| {
            let file = tree.opened_file(&handle)?;
            let file = tree.nodes.get_mut(&file).unwrap();
            let end = offset as usize + data.len();
            if file.data.len() < end {
                file.data.resize(end, 0);
            }
            file.data[offset as usize..end].copy_from_slice(&data);
            Ok(ok(id))
        })
        .await
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, StatusCode> {
        self.serve(format!("read {handle}"), |tree| {
            let data = &tree.nodes[&tree.opened_file(&handle)?].data;
            let from = data.len().min(offset as usize);
            let to = data.len().min(from + len as usize);
            match from == to {
                true => Err(StatusCode::Eof),
                false => Ok(Data {
                    id,
                    data: data[from..to].to_vec(),
                }),
            }
        })
        .await
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, StatusCode> {
        self.serve(format!("opendir {path}"), |tree| {
            let path = tree.resolve(&path, true)?;
            if !tree.node(&path, false)?.is(DIR) {
                return Err(StatusCode::Failure);
            }
            let listed = false;
            let handle = tree.hand_out(Opened::Dir { path, listed })?;
            Ok(Handle { id, handle })
        })
        .await
    }

    /// Everything in the folder on the first call.
    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, StatusCode> {
        self.serve(format!("readdir {handle}"), |tree| {
            let folder = match tree.opened.get_mut(&handle.parse().unwrap()) {
                Some(Opened::Dir { listed: true, .. }) => return Err(StatusCode::Eof),
                Some(Opened::Dir { path, listed }) => {
                    *listed = true;
                    format!("{path}/")
                }
                _ => return Err(StatusCode::Failure),
            };
            let entries = tree.names.iter().filter_map(|(path, node)| {
                let name = path.strip_prefix(&folder)?;
                let entry = || File::new(name, tree.attrs(&tree.nodes[node]));
                (!name.contains('/')).then(entry)
            });
            let files = entries.collect();
            Ok(Name { id, files })
        })
        .await
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, StatusCode> {
        self.serve(format!("rmdir {path}"), |tree| {
            let path = tree.resolve(&path, false)?;
            let inside = format!("{path}/");
            if !tree.node(&path, false)?.is(DIR)
                || tree.names.keys().any(|name| name.starts_with(&inside))
            {
                return Err(StatusCode::Failure);
            }
            tree.names.remove(&path);
            Ok(ok(id))
        })
        .await
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, StatusCode> {
        self.serve(format!("realpath {path}"), |tree| {
            let files = vec![File::dummy(tree.resolve(&path, true)?)];
            Ok(Name { id, files })
        })
        .await
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        self.serve(format!("lstat {path}"), |tree| {
            let attrs = tree.attrs(&tree.nodes[&tree.id(&path, false)?]);
            Ok(Attrs { id, attrs })
        })
        .await
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        self.serve(format!("stat {path}"), |tree| {
            let attrs = tree.attrs(&tree.nodes[&tree.id(&path, true)?]);
            Ok(Attrs { id, attrs })
        })
        .await
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, StatusCode> {
        self.serve(format!("fstat {handle}"), |tree| {
            let node = &tree.nodes[&tree.opened_file(&handle)?];
            let mut attrs = tree.attrs(node);
            if tree.windows {
                let writable = node.mode & 0o200 != 0;
                attrs.permissions = Some(REG | if writable { 0o666 } else { 0o444 });
            }
            Ok(Attrs { id, attrs })
        })
        .await
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        self.serve(format!("setstat {path}"), |tree| {
            let node = tree.id(&path, true)?;
            tree.setstat(node, attrs).map(|()| ok(id))
        })
        .await
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        self.serve(format!("fsetstat {handle}"), |tree| {
            let node = tree.opened_file(&handle)?;
            tree.setstat(node, attrs).map(|()| ok(id))
        })
        .await
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, StatusCode> {
        self.serve(format!("remove {filename}"), |tree| {
            let path = tree.resolve(&filename, false)?;
            let node = tree.node(&path, false)?;
            if node.is(DIR) {
                return Err(StatusCode::Failure);
            }
            if node.mode & 0o200 == 0 && tree.windows {
                return Err(StatusCode::PermissionDenied);
            }
            tree.names.remove(&path);
            Ok(ok(id))
        })
        .await
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        self.serve(format!("mkdir {path}"), |tree| {
            let path = tree.slot(&path)?;
            if tree.names.contains_key(&path) {
                return Err(StatusCode::Failure);
            }
            let (uid, gid) = (tree.uid, tree.gids[0]);
            tree.put(
                &path,
                Node {
                    mode: DIR | 0o755,
                    uid,
                    gid,
                    data: Vec::new(),
                },
            );
            // The number of a request nobody made.
            Ok(ok(if tree.answers_mkdir { id } else { !id }))
        })
        .await
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, StatusCode> {
        self.serve(format!("rename {oldpath} {newpath}"), |tree| {
            let over = tree.rename_replaces;
            tree.rename(&oldpath, &newpath, over).map(|()| ok(id))
        })
        .await
    }

    async fn readlink(&mut self, id: u32, path: String) -> Result<Name, StatusCode> {
        self.serve(format!("readlink {path}"), |tree| {
            let link = tree.node(&path, false)?;
            if !link.is(LNK) {
                return Err(StatusCode::Failure);
            }
            let text = String::from_utf8(link.data.clone()).unwrap();
            Ok(Name {
                id,
                files: vec![File::dummy(text)],
            })
        })
        .await
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, StatusCode> {
        if request == "limits@openssh.com"
            && let Some(max) = self.tree().max_open_handles
        {
            // Of packets, reads, writes and handles. Zero is for none known.
            let data = [0, 0, 0, max].map(u64::to_be_bytes).concat();
            return Ok(ExtendedReply { id, data }.into());
        }
        if request != "posix-rename@openssh.com" {
            return Err(StatusCode::OpUnsupported);
        }
        let mut rest = data.as_slice();
        let mut string = || {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            let text = String::from_utf8(rest[4..4 + len].to_vec()).unwrap();
            rest = &rest[4 + len..];
            text
        };
        let (from, to) = (string(), string());
        self.serve(format!("posix-rename {from} {to}"), |tree| {
            tree.rename(&from, &to, true).map(|()| ok(id).into())
        })
        .await
    }
}
