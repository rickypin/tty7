//! What the phone keeps between launches: the key it is known by, and the
//! machines it has paired with.
//!
//! Neither can be had back once it is written over. The machines let this phone
//! in by its key, and are reached by what the list says of them. So only a file
//! that is not there counts as empty. One that cannot be read is an error, and
//! one that reads as nothing sensible is put aside before another takes its
//! place, and only to pair.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Context as _;
use iroh::SecretKey;
use tty7_mobile_client::Host;

pub struct Store {
    dir: PathBuf,
    /// Held while the list is read, changed and written.
    changing: Mutex<()>,
}

/// What a file holds, for one that could be read.
enum Kept<T> {
    /// It is not there.
    Nothing,
    Good(T),
    Damaged,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            changing: Mutex::new(()),
        }
    }

    fn hosts_path(&self) -> PathBuf {
        self.dir.join("hosts.json")
    }

    fn key_path(&self) -> PathBuf {
        self.dir.join("phone.key")
    }

    fn read_hosts(&self) -> anyhow::Result<Kept<Vec<Host>>> {
        let read = |bytes: &[u8]| serde_json::from_slice(bytes).ok();
        kept(&self.hosts_path(), read).context("could not read the paired machines")
    }

    pub fn hosts(&self) -> anyhow::Result<Vec<Host>> {
        match self.read_hosts()? {
            Kept::Nothing => Ok(Vec::new()),
            Kept::Good(hosts) => Ok(hosts),
            Kept::Damaged => anyhow::bail!("the list of paired machines is damaged — pair again"),
        }
    }

    /// Whether a machine could be added now. For asking before a pairing code
    /// is spent, as it works only once.
    pub fn can_add(&self) -> anyhow::Result<()> {
        self.read_hosts().map(|_| ())
    }

    /// Adds `host`, or puts it in the place of the one with its id.
    pub fn add(&self, host: Host) -> anyhow::Result<()> {
        let _turn = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        let (mut hosts, damaged) = match self.read_hosts()? {
            Kept::Nothing => (Vec::new(), false),
            Kept::Good(hosts) => (hosts, false),
            Kept::Damaged => (Vec::new(), true),
        };
        hosts.retain(|h| h.id != host.id);
        hosts.push(host);
        self.save(&hosts, damaged)
    }

    pub fn remove(&self, id: &str) -> anyhow::Result<()> {
        let _turn = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        let mut hosts = self.hosts()?;
        hosts.retain(|h| h.id != id);
        self.save(&hosts, false)
    }

    fn save(&self, hosts: &[Host], damaged: bool) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(hosts)?;
        replace(&self.hosts_path(), &bytes, damaged).context("could not save the paired machines")
    }

    /// The phone's identity, made the first time it is asked for. Kept in the
    /// app's private data directory; moving it to the Keychain / Keystore is a
    /// follow-up.
    ///
    /// A damaged one is replaced only `to_pair`: the machines paired so far do
    /// not know the new one, and are to be paired again.
    pub fn key(&self, to_pair: bool) -> anyhow::Result<SecretKey> {
        let path = self.key_path();
        let read = |bytes: &[u8]| Some(SecretKey::from_bytes(bytes.try_into().ok()?));
        let damaged = match kept(&path, read).context("could not read this phone's pairing key")? {
            Kept::Good(key) => return Ok(key),
            Kept::Nothing => false,
            Kept::Damaged if to_pair => true,
            Kept::Damaged => anyhow::bail!("this phone's pairing key is damaged — pair again"),
        };
        let key = SecretKey::generate();
        replace(&path, &key.to_bytes(), damaged)
            .context("could not save this phone's pairing key")?;
        Ok(key)
    }
}

fn kept<T>(path: &Path, read: impl FnOnce(&[u8]) -> Option<T>) -> std::io::Result<Kept<T>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(read(&bytes).map_or(Kept::Damaged, Kept::Good)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Kept::Nothing),
        Err(e) => Err(e),
    }
}

/// Written whole beside `path` and on the disk before it takes its place, so
/// that an app killed halfway leaves the old one. A `damaged` one is put aside,
/// once there is something to take its place.
fn replace(path: &Path, bytes: &[u8], damaged: bool) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    if damaged {
        put_aside(path)?;
    }
    std::fs::rename(tmp, path)
}

/// Renames `path` to a name next to it that is known to be free.
fn put_aside(path: &Path) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut n = 1;
    loop {
        let aside = path.with_file_name(format!("{name}.damaged-{n}"));
        if !aside.try_exists()? {
            return std::fs::rename(path, aside);
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of the test's own, gone at its end.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let name = format!("tty7-mobile-store-{}-{name}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn store(&self) -> Store {
            Store::new(self.0.clone())
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            std::fs::write(self.0.join(name), bytes).unwrap();
        }

        fn read(&self, name: &str) -> Vec<u8> {
            std::fs::read(self.0.join(name)).unwrap()
        }

        /// The names of all files, sorted.
        fn files(&self) -> Vec<String> {
            let mut files: Vec<_> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            files.sort();
            files
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn host(id: &str, name: &str) -> Host {
        serde_json::from_value(serde_json::json!({"id": id, "name": name})).unwrap()
    }

    fn names(store: &Store) -> Vec<String> {
        store.hosts().unwrap().into_iter().map(|h| h.name).collect()
    }

    #[test]
    fn a_new_phone_starts_empty_and_keeps_what_it_is_given() {
        let dir = Dir::new("new");
        let store = Store::new(dir.0.join("not/made/yet"));
        assert_eq!(names(&store), Vec::<String>::new());
        store.can_add().unwrap();
        store.add(host("a", "studio")).unwrap();
        store.add(host("b", "laptop")).unwrap();
        store.add(host("a", "studio again")).unwrap();
        assert_eq!(names(&store), ["laptop", "studio again"]);
        store.remove("b").unwrap();
        assert_eq!(names(&store), ["studio again"]);
        let key = store.key(false).unwrap();
        for to_pair in [false, true] {
            let again = Store::new(store.dir.clone()).key(to_pair).unwrap();
            assert_eq!(again.to_bytes(), key.to_bytes());
        }
    }

    /// A directory in a file's place is read as an error on every system, and
    /// also for a user who may read everything.
    #[test]
    fn what_cannot_be_read_is_an_error_and_is_left_alone() {
        let dir = Dir::new("unreadable");
        std::fs::create_dir(dir.0.join("hosts.json")).unwrap();
        std::fs::create_dir(dir.0.join("phone.key")).unwrap();
        let store = dir.store();
        assert!(store.hosts().is_err());
        assert!(store.can_add().is_err());
        assert!(store.add(host("a", "studio")).is_err());
        assert!(store.remove("a").is_err());
        assert!(store.key(false).is_err());
        assert!(store.key(true).is_err());
        assert_eq!(dir.files(), ["hosts.json", "phone.key"]);
    }

    #[test]
    fn a_damaged_list_is_said_to_be_and_is_put_aside_to_pair() {
        let dir = Dir::new("damaged-list");
        let store = dir.store();
        for (n, damaged) in [&b""[..], b"[{\"id\": \"a\", \"na"].into_iter().enumerate() {
            dir.write("hosts.json", damaged);
            let said = store.hosts().unwrap_err().to_string();
            assert!(said.contains("damaged"), "{said}");
            assert!(store.remove("a").is_err());
            assert_eq!(dir.read("hosts.json"), damaged);

            store.can_add().unwrap();
            store.add(host("b", "laptop")).unwrap();
            assert_eq!(names(&store), ["laptop"]);
            let aside = format!("hosts.json.damaged-{}", n + 1);
            assert_eq!(dir.read(&aside), damaged);
        }
        assert_eq!(dir.read("hosts.json.damaged-1"), b"");
    }

    #[test]
    fn a_damaged_key_is_replaced_only_to_pair() {
        let dir = Dir::new("damaged-key");
        let store = dir.store();
        dir.write("phone.key", b"short");
        let said = store.key(false).unwrap_err().to_string();
        assert!(said.contains("damaged"), "{said}");
        assert_eq!(dir.files(), ["phone.key"]);
        let key = store.key(true).unwrap();
        assert_eq!(dir.read("phone.key"), key.to_bytes());
        assert_eq!(dir.read("phone.key.damaged-1"), b"short");
        assert_eq!(store.key(false).unwrap().to_bytes(), key.to_bytes());
    }

    /// As with a full disk.
    #[test]
    fn what_is_damaged_stays_while_nothing_can_take_its_place() {
        let dir = Dir::new("unwritable");
        let store = dir.store();
        dir.write("hosts.json", b"[{");
        dir.write("phone.key", b"short");
        std::fs::create_dir(dir.0.join("hosts.tmp")).unwrap();
        std::fs::create_dir(dir.0.join("phone.tmp")).unwrap();
        assert!(store.add(host("a", "studio")).is_err());
        assert!(store.key(true).is_err());
        assert_eq!(dir.read("hosts.json"), b"[{");
        assert_eq!(dir.read("phone.key"), b"short");
    }

    /// A link that leads to itself is there, but asking what it leads to is
    /// an error.
    #[cfg(unix)]
    #[test]
    fn a_copy_that_cannot_be_looked_at_is_not_written_over() {
        let dir = Dir::new("aside-unknown");
        let store = dir.store();
        dir.write("hosts.json", b"[{");
        let aside = dir.0.join("hosts.json.damaged-1");
        std::os::unix::fs::symlink(&aside, &aside).unwrap();
        assert!(store.add(host("a", "studio")).is_err());
        assert!(aside.is_symlink());
        assert_eq!(dir.read("hosts.json"), b"[{");
    }

    /// As when the app is killed while it writes: what it wrote so far is
    /// beside the list, not in it.
    #[test]
    fn a_half_written_list_is_not_the_list() {
        let dir = Dir::new("half");
        let store = dir.store();
        store.add(host("a", "studio")).unwrap();
        dir.write("hosts.tmp", b"[{\"id");
        assert_eq!(names(&store), ["studio"]);
        store.add(host("b", "laptop")).unwrap();
        assert_eq!(names(&store), ["studio", "laptop"]);
        assert_eq!(dir.files(), ["hosts.json"]);
    }
}
