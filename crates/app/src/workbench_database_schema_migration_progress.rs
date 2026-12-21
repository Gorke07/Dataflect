//! Local write-ahead progress for reviewed, independently committed MySQL-family DDL.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Write as _};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use super::super::{Endpoint, audit, driver::MigrationStep, migration};

const DIRECTORY: &str = "database-schema-migrations";
const VERSION: u8 = 1;
const MAX_RECORD_BYTES: u64 = 8 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum State {
    Pending,
    Started,
    Applied,
    Stopped,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Group {
    pub(in super::super) table: String,
    pub(in super::super) changes: usize,
    pub(in super::super) state: State,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Record {
    version: u8,
    scope: String,
    generation: [u8; 16],
    pub(in super::super) groups: Vec<Group>,
}

impl Record {
    fn valid(&self, scope: &str) -> bool {
        if self.version != VERSION || self.scope != scope || !(1..=migration::MAX_MYSQL_APPLY_TABLES).contains(&self.groups.len()) {
            return false;
        }
        let mut tables = BTreeSet::new();
        let mut end_of_prefix = false;
        for group in &self.groups {
            if group.table.is_empty()
                || group.table.len() > 63
                || !group.table.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || !tables.insert(group.table.to_ascii_lowercase())
                || !MigrationStep::valid_count(group.changes)
                || end_of_prefix && group.state != State::Pending
            {
                return false;
            }
            end_of_prefix |= group.state != State::Applied;
        }
        MigrationStep::valid_count(self.groups.iter().map(|group| group.changes).sum())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in super::super) struct Unavailable;

struct Store {
    directory: PathBuf,
    scope: String,
}

impl Store {
    fn open(root: &Path, scope: &str, create: bool) -> Result<Option<Self>, Unavailable> {
        if scope.len() != 64 || !scope.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')) {
            return Err(Unavailable);
        }
        let directory = root.join(DIRECTORY);
        match directory.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() && !audit::is_reparse_point(&metadata) && audit::is_private(&metadata) => {}
            Ok(_) => return Err(Unavailable),
            Err(error) if error.kind() == io::ErrorKind::NotFound && create => {
                crate::fsutil::create_private_dir(&directory).map_err(|_| Unavailable)?;
                let metadata = directory.symlink_metadata().map_err(|_| Unavailable)?;
                if !metadata.is_dir() || audit::is_reparse_point(&metadata) || !audit::is_private(&metadata) {
                    return Err(Unavailable);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Unavailable),
        }
        #[cfg(windows)]
        crate::fsutil::acl::protect_required(&directory, true).map_err(|_| Unavailable)?;
        let directory = directory.canonicalize().map_err(|_| Unavailable)?;
        Ok(Some(Self { directory, scope: scope.to_owned() }))
    }

    fn read(&self) -> Result<Option<Record>, Unavailable> {
        audit::read_optional(&self.directory.join(format!("{}.json", self.scope)), MAX_RECORD_BYTES)
            .map_err(|_| Unavailable)?
            .map(|bytes| {
                let record: Record = serde_json::from_slice(&bytes).map_err(|_| Unavailable)?;
                record.valid(&self.scope).then_some(record).ok_or(Unavailable)
            })
            .transpose()
    }

    fn lock(&self) -> Result<File, Unavailable> {
        let path = self.directory.join(format!("{}.lock", self.scope));
        let file = match crate::fsutil::create_private(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => audit::open_regular(&path, true, 0).map_err(|_| Unavailable)?,
            Err(_) => return Err(Unavailable),
        };
        crate::fsutil::try_lock_settled(&file).map_err(|_| Unavailable)?;
        Ok(file)
    }

    fn write(&self, record: &Record) -> Result<(), Unavailable> {
        let bytes = serde_json::to_vec(record).map_err(|_| Unavailable)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(Unavailable);
        }
        let mut staged = tempfile::Builder::new().prefix(".migration-").tempfile_in(&self.directory).map_err(|_| Unavailable)?;
        #[cfg(windows)]
        crate::fsutil::acl::protect_required(staged.path(), false).map_err(|_| Unavailable)?;
        staged.write_all(&bytes).map_err(|_| Unavailable)?;
        staged.as_file().sync_all().map_err(|_| Unavailable)?;
        staged.persist(self.directory.join(format!("{}.json", self.scope))).map_err(|_| Unavailable)?;
        #[cfg(unix)]
        {
            File::open(&self.directory).and_then(|directory| directory.sync_all()).map_err(|_| Unavailable)?;
            let parent = self.directory.parent().ok_or(Unavailable)?;
            File::open(parent).and_then(|directory| directory.sync_all()).map_err(|_| Unavailable)?;
        }
        Ok(())
    }
}

fn state_root() -> Result<PathBuf, Unavailable> {
    crate::workbench::state_path().and_then(|path| path.parent().map(Path::to_owned)).ok_or(Unavailable)
}

pub(in super::super) fn scope_key(endpoint: &Endpoint, schema: &str) -> String {
    let host = endpoint.host.parse::<IpAddr>().map_or_else(|_| endpoint.host.to_ascii_lowercase(), |address| address.to_canonical().to_string());
    // Users on the same route and schema share a write lease, including after profile edits.
    // Jump hosts join the identity only when there are any, so leases of routes without them keep their keys.
    let bytes = if endpoint.ssh_jumps().is_empty() {
        serde_json::to_vec(&(endpoint.engine, host, endpoint.port, endpoint.ssh_bastion(), schema))
    } else {
        serde_json::to_vec(&(endpoint.engine, host, endpoint.port, endpoint.ssh_bastion(), endpoint.ssh_jumps(), schema))
    }
    .expect("an endpoint identity consists of finite scalar values");
    digest(&SHA256, &bytes).as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(in super::super) fn read(scope: &str) -> Result<Option<Record>, Unavailable> {
    read_at(&state_root()?, scope)
}

fn read_at(root: &Path, scope: &str) -> Result<Option<Record>, Unavailable> {
    Store::open(root, scope, false)?.map(|store| store.read()).transpose().map(Option::flatten)
}

pub(super) struct Run {
    store: Store,
    record: Record,
    _lock: File,
}

impl Run {
    pub(super) fn start(scope: &str, previous: Option<&Record>, groups: &[Group]) -> Result<Self, Unavailable> {
        Self::start_at(&state_root()?, scope, previous, groups)
    }

    fn start_at(root: &Path, scope: &str, previous: Option<&Record>, groups: &[Group]) -> Result<Self, Unavailable> {
        let store = Store::open(root, scope, true)?.ok_or(Unavailable)?;
        let lock = store.lock()?;
        if store.read()?.as_ref() != previous || groups.iter().any(|group| group.state != State::Pending) {
            return Err(Unavailable);
        }
        let mut generation = [0; 16];
        SystemRandom::new().fill(&mut generation).map_err(|_| Unavailable)?;
        let record = Record { version: VERSION, scope: scope.to_owned(), generation, groups: groups.to_vec() };
        if !record.valid(scope) {
            return Err(Unavailable);
        }
        store.write(&record)?;
        Ok(Self { store, record, _lock: lock })
    }

    pub(super) fn set(&mut self, index: usize, state: State) -> Result<(), Unavailable> {
        let mut next = self.record.clone();
        let group = next.groups.get_mut(index).ok_or(Unavailable)?;
        if !matches!((group.state, state), (State::Pending, State::Started) | (State::Started, State::Applied | State::Stopped | State::Unknown)) {
            return Err(Unavailable);
        }
        group.state = state;
        if !next.valid(&self.store.scope) || self.store.read()?.as_ref() != Some(&self.record) {
            return Err(Unavailable);
        }
        self.store.write(&next)?;
        self.record = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_keys_keep_their_digests() {
        // Pinned before jump hosts existed: leases of direct and bastion routes keep these keys.
        let direct = Endpoint::from_parts(super::super::Engine::Postgres, "writer", "DB.Example", 5432, "app").unwrap();
        assert_eq!(scope_key(&direct, "public"), "62abd6a5871a4adc8d432bffee8cb5df153a833b22d701d1fa7c6f824849e3e9");
        let routed = direct.with_ssh_bastion(Some("edge")).unwrap();
        assert_eq!(scope_key(&routed, "public"), "ef19d6f474e69f81ef14be1bd112ad9d80701eddb30077a0a6b276c43a52eaf3");
    }

    #[test]
    fn jump_hosts_change_the_lease_in_order() {
        let routed = Endpoint::from_parts(super::super::Engine::Postgres, "writer", "db.example", 5432, "app").unwrap().with_ssh_bastion(Some("edge")).unwrap();
        let chain = |names: &[&str]| routed.clone().with_ssh_jumps(&names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>()).unwrap();
        let one = scope_key(&chain(&["a", "b"]), "public");
        assert_ne!(one, scope_key(&routed, "public"));
        assert_ne!(one, scope_key(&chain(&["b", "a"]), "public"));
        assert_eq!(one, scope_key(&chain(&["a", "b"]), "public"));
    }

    fn groups() -> [Group; 3] {
        ["accounts", "inventory", "orders"].map(|table| Group { table: table.into(), changes: 1, state: State::Pending })
    }

    fn states(record: &Record) -> Vec<State> {
        record.groups.iter().map(|group| group.state).collect()
    }

    #[test]
    fn progress_uses_the_compared_catalog_instead_of_the_login_defaults() {
        use super::super::super::Engine;

        let first = Endpoint::parse_for(Engine::Mysql, "writer@db.example.com Main").unwrap();
        let other = Endpoint::parse_for(Engine::Mysql, "different@DB.EXAMPLE.COM main").unwrap();
        assert_eq!(scope_key(&first, "Main"), scope_key(&other, "Main"));
        assert_ne!(scope_key(&first, "Main"), scope_key(&first, "main"));
    }

    #[test]
    fn incomplete_run_retains_acknowledged_prefix_and_uncertain_table_across_reopen() {
        let root = tempfile::tempdir().unwrap();
        let scope = "a".repeat(64);
        let read = || read_at(root.path(), &scope).unwrap();
        assert!(read().is_none());
        let mut run = Run::start_at(root.path(), &scope, None, &groups()).unwrap();
        assert!(run.set(1, State::Started).is_err());
        run.set(0, State::Started).unwrap();
        run.set(0, State::Applied).unwrap();
        run.set(1, State::Started).unwrap();
        assert!(Run::start_at(root.path(), &scope, read().as_ref(), &groups()).is_err());
        drop(run);

        let interrupted = read().unwrap();
        assert_eq!(states(&interrupted), [State::Applied, State::Started, State::Pending]);
        assert!(Run::start_at(root.path(), &scope, None, &groups()).is_err());
        let mut next = Run::start_at(root.path(), &scope, Some(&interrupted), &groups()[2..]).unwrap();
        next.set(0, State::Started).unwrap();
        next.set(0, State::Unknown).unwrap();
        drop(next);
        assert_eq!(states(&read().unwrap()), [State::Unknown]);
        assert!(Run::start_at(root.path(), &scope, Some(&interrupted), &groups()).is_err());
    }

    #[test]
    fn invalid_progress_blocks_new_dispatch_and_is_left_as_evidence() {
        let root = tempfile::tempdir().unwrap();
        let scope = "b".repeat(64);
        let mut run = Run::start_at(root.path(), &scope, None, &groups()).unwrap();
        let path = run.store.directory.join(format!("{scope}.json"));
        let invalid = br#"{"version":1,"groups":[]}"#;
        std::fs::write(&path, invalid).unwrap();
        assert_eq!(run.set(0, State::Started), Err(Unavailable));
        drop(run);
        assert_eq!(read_at(root.path(), &scope), Err(Unavailable));
        assert!(Run::start_at(root.path(), &scope, None, &groups()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), invalid);
    }
}
