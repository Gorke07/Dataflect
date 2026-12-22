//! Keep a write-ahead receipt and reconcile its expected destination rows.

use super::*;
use crate::workbench::database_glue::transfer_journal::{self as journal, Batch, Pending, Row, Store};
use driver::data::Digest;
use driver::{DataTransferEndpoint, DataTransferPlan, KeyPart};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

pub(super) enum Recovery {
    None,
    Verified,
    Pending(Pending),
}

pub(super) enum ManualLease {
    Snapshot(journal::ScopeLease),
    Indexed(journal::Lease),
}

impl ManualLease {
    pub(super) fn finish(self) -> std::io::Result<()> {
        match self {
            Self::Snapshot(_guard) => Ok(()),
            Self::Indexed(lease) => lease.finish(),
        }
    }
}

pub(super) enum JobRecovery {
    Cleared(journal::Job),
    Pending(Pending),
}

fn hex(hash: Sha256) -> String {
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn scope(endpoint: &Endpoint, table: &RemoteRelation) -> String {
    let mut hash = Sha256::new();
    hash.update(b"codeyard-transfer-scope-v1");
    hash.update(endpoint.port.to_be_bytes());
    // A MySQL database is a schema of its server, so its tables are named by schema alone. A PostgreSQL or SQL Server
    // database is a namespace of its own: two databases on one server hold distinct tables of the same schema and name.
    // The PostgreSQL and MySQL parts stay as they were, so journals written before SQL Server keep their scopes.
    let (engine, database) = match endpoint.engine {
        Engine::Postgres => ("postgres", endpoint.database.as_str()),
        Engine::Mysql => ("mysql", ""),
        Engine::SqlServer => ("sqlserver", endpoint.database.as_str()),
        Engine::Cockroach => ("cockroach", endpoint.database.as_str()),
        Engine::ClickHouse => ("clickhouse", endpoint.database.as_str()),
        // Unreachable: DuckDB has no data comparison. Its file names the scope, not a database.
        Engine::DuckDb => ("duckdb", endpoint.path().unwrap_or_default()),
        // Unreachable for Redis and MongoDB too: neither has a data comparison.
        Engine::Redis => ("redis", endpoint.database.as_str()),
        Engine::MongoDb => ("mongodb", endpoint.database.as_str()),
    };
    // Jump hosts add one part only when there are any, so routes without them keep their scopes. The parts are
    // length-prefixed, so the extra part cannot make one scope read as another; an alias holds no comma.
    let jumps = endpoint.ssh_jumps().iter().map(|jump| jump.to_ascii_lowercase()).collect::<Vec<_>>().join(",");
    let host = endpoint.host.trim_end_matches('.').to_ascii_lowercase();
    let bastion = endpoint.ssh_bastion.as_deref().unwrap_or_default().to_ascii_lowercase();
    let mut parts = vec![engine, &host, &bastion];
    if !jumps.is_empty() {
        parts.push(&jumps);
    }
    parts.extend([database, &table.schema, &table.name]);
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hex(hash)
}

pub(super) fn key_digest(key: &[KeyPart]) -> Digest {
    let mut hash = Sha256::new();
    let typed = key.iter().any(|part| part.is_tagged());
    if typed {
        hash.update(b"codeyard-transfer-typed-key-v1");
    } else {
        // Preserve exact receipts and checkpoints created before UUID keys were supported.
        hash.update(b"codeyard-transfer-signed-key-v1");
    }
    for part in key {
        match part {
            KeyPart::Integer(value) => {
                if typed {
                    hash.update([0]);
                }
                hash.update(value.to_be_bytes());
            }
            KeyPart::Uuid { uuid } => {
                hash.update([1]);
                hash.update(uuid.as_bytes());
            }
            KeyPart::Unsigned { unsigned } => {
                hash.update([2]);
                hash.update(unsigned.to_be_bytes());
            }
        }
    }
    Digest::from_bytes(hash.finalize().into())
}

fn target_identity(profile: &Profile) -> Option<String> {
    let encoded = serde_json::to_vec(&(profile.id(), &profile.endpoint, &profile.ca)).ok()?;
    let mut hash = Sha256::new();
    hash.update(b"codeyard-transfer-target-trust-v1");
    hash.update(encoded);
    Some(hex(hash))
}

pub(super) fn begin(profile: &Profile, table: &RemoteRelation, plan: &DataTransferPlan) -> std::io::Result<ManualLease> {
    let store = Store::open_default()?;
    let scope = scope(&profile.endpoint, table);
    match batch(scope.clone(), plan) {
        Some(batch) => {
            let identity = target_identity(profile).ok_or_else(|| std::io::Error::other("Could not bind the target connection trust to the transfer."))?;
            store.begin(batch, identity).map(ManualLease::Indexed)
        }
        None => store.guard_manual(&scope).map(ManualLease::Snapshot),
    }
}

pub(super) fn batch(scope: String, plan: &DataTransferPlan) -> Option<Batch> {
    let (source_layout, target_layout, rows) = plan.indexed_witness()?;
    Some(Batch {
        scope,
        source_layout: source_layout.hex(),
        target_layout: target_layout.hex(),
        rows: rows
            .iter()
            .map(|row| Row { key: key_digest(&row.key).hex(), before: row.target_revision.map(Digest::hex), after: row.source_revision.hex() })
            .collect(),
    })
}

pub(super) fn inspect(store: &Store, pending: Pending, pair: &Pair, table: &RemoteRelation, token: &QueryCancellation) -> Recovery {
    let login = &pair.target_login;
    if target_identity(&pair.target.profile).is_some_and(|identity| pending.matches_target_identity(&identity))
        && target_keys(login, table, &pending.batch, token).is_some_and(|keys| target_matches(login, table, &pending.batch, &keys, token) == Some(Match::After))
        && !token.is_cancelled()
        && let Ok(_transaction) = pair.target.store.transaction()
        && pair.ensure_current().is_ok()
        && store.resolve(&pending).is_ok()
    {
        Recovery::Verified
    } else {
        Recovery::Pending(pending)
    }
}

pub(super) fn inspect_job(
    store: &Store,
    pending: Pending,
    pair: &Pair,
    source_table: &RemoteRelation,
    target_table: &RemoteRelation,
    token: &QueryCancellation,
) -> JobRecovery {
    let batch = &pending.batch;
    // Prefer source keys since the target can legitimately lack planned inserts.
    let source_keys = Digest::from_hex(&batch.source_layout).and_then(|layout| locate_keys(&pair.source_login, source_table, layout, &batch.rows, token));
    let can_verify_before = source_keys.is_some();
    let target = &pair.target_login;
    let keys = source_keys.or_else(|| target_keys(target, target_table, batch, token));
    let matches = keys.and_then(|keys| target_matches(target, target_table, batch, &keys, token));
    if !token.is_cancelled()
        && let Ok(_transaction) = pair.target.store.transaction()
        && pair.ensure_current().is_ok()
    {
        let current = match matches {
            Some(Match::After) => store.resolve_job(&pending).ok(),
            Some(Match::Before) if can_verify_before => store.resolve_job_not_applied(&pending).ok(),
            _ => None,
        };
        if let Some(job) = current {
            return JobRecovery::Cleared(job);
        }
    }
    JobRecovery::Pending(pending)
}

pub(super) fn acknowledge(pending: &Pending) -> std::io::Result<()> {
    Store::open_default()?.resolve(pending)
}

fn target_keys(login: &Login, table: &RemoteRelation, batch: &Batch, token: &QueryCancellation) -> Option<Vec<Vec<KeyPart>>> {
    locate_keys(login, table, Digest::from_hex(&batch.target_layout)?, &batch.rows, token)
}

fn locate_keys(login: &Login, table: &RemoteRelation, layout: Digest, rows: &[Row], token: &QueryCancellation) -> Option<Vec<Vec<KeyPart>>> {
    let mut keys = rows.iter().map(|row| Some((Digest::from_hex(&row.key)?, None))).collect::<Option<BTreeMap<_, Option<Vec<KeyPart>>>>>()?;
    let mut remaining = keys.len();
    let mut cursor = None;
    let mut reader = DataPageReader::new(login, table, token);
    while remaining != 0 {
        let page = reader.read(cursor.as_ref()).ok()?;
        if cursor.is_none() && page.layout_revision != Some(layout) {
            return None;
        }
        cursor = page.next_cursor();
        for row in page.rows {
            if let Some(slot) = keys.get_mut(&key_digest(&row.key))
                && slot.is_none()
            {
                *slot = Some(row.key);
                remaining -= 1;
            }
        }
        if cursor.is_none() && remaining != 0 {
            return None;
        }
    }
    rows.iter().map(|row| keys.remove(&Digest::from_hex(&row.key)?).flatten()).collect()
}

#[derive(Eq, PartialEq)]
enum Match {
    Before,
    After,
}

fn target_matches(login: &Login, table: &RemoteRelation, batch: &Batch, keys: &[Vec<KeyPart>], token: &QueryCancellation) -> Option<Match> {
    let layout = Digest::from_hex(&batch.target_layout)?;
    let target = DataTransferEndpoint { endpoint: &login.endpoint, password: &login.password, ca: login.ca.as_deref(), relation: table };
    let current = driver::data_probe(target, layout, keys, token).ok()?;
    if current.iter().zip(&batch.rows).all(|(revision, row)| *revision == Digest::from_hex(&row.after)) {
        Some(Match::After)
    } else if current.iter().zip(&batch.rows).all(|(revision, row)| *revision == row.before.as_deref().and_then(Digest::from_hex)) {
        Some(Match::Before)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_binding_changes_with_tls_trust_even_when_target_scope_is_unchanged() {
        let endpoint = Endpoint::parse("reader@127.0.0.1 sample").unwrap();
        let table = RemoteRelation { schema: "public".into(), name: "events".into(), kind: "table".into() };
        let original = Profile::new("Sample", endpoint, None, Environment::Staging).unwrap();
        let mut rotated = original.clone();
        rotated.ca = Some("-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n".into());
        assert_eq!(scope(&original.endpoint, &table), scope(&rotated.endpoint, &table));
        let original_binding = target_identity(&original).unwrap();
        let rotated_binding = target_identity(&rotated).unwrap();
        assert_ne!(original_binding, rotated_binding);
        let resumed: Profile = serde_json::from_slice(&serde_json::to_vec(&rotated).unwrap()).unwrap();
        assert_eq!(target_identity(&resumed), Some(rotated_binding));
    }

    #[test]
    fn postgres_and_mysql_scopes_keep_the_digests_of_existing_journals() {
        // Pinned from the scope function before SQL Server tables had scopes of their own: receipts and jobs already on
        // disk are found by these exact values.
        let table = |schema: &str, name: &str| RemoteRelation { schema: schema.into(), name: name.into(), kind: "table".into() };
        let postgres = Endpoint::from_parts(Engine::Postgres, "reader", "DB.Example.", 5432, "sales").unwrap();
        assert_eq!(scope(&postgres, &table("public", "events")), "015bf7f3f34c5d1fac6f449e0bb152c5b1e464251d38a7826f03456f9253bc79");
        let mysql = Endpoint::from_parts(Engine::Mysql, "reader", "db.example", 3306, "shop").unwrap();
        assert_eq!(scope(&mysql, &table("shop", "orders")), "66b31ca7f549b8d3094202c4caba70ed856985b120c29c8e88d736d2e2e52b13");
    }

    #[test]
    fn bastion_scopes_keep_their_digests() {
        // Pinned before jump hosts existed: a journal through a bastion alone keeps this scope.
        let table = RemoteRelation { schema: "public".into(), name: "events".into(), kind: "table".into() };
        let routed = Endpoint::from_parts(Engine::Postgres, "reader", "db.example", 5432, "sales").unwrap().with_ssh_bastion(Some("Edge")).unwrap();
        assert_eq!(scope(&routed, &table), "00765e97c5de5b241e6ed593fcea0d52f097e02c616c933977963286b724a1b2");
    }

    #[test]
    fn jump_hosts_change_the_scope_in_order() {
        let table = RemoteRelation { schema: "public".into(), name: "events".into(), kind: "table".into() };
        let routed = Endpoint::from_parts(Engine::Postgres, "reader", "db.example", 5432, "sales").unwrap().with_ssh_bastion(Some("Edge")).unwrap();
        let chain = |names: &[&str]| routed.clone().with_ssh_jumps(&names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>()).unwrap();
        let one = scope(&chain(&["a", "b"]), &table);
        assert_ne!(one, scope(&routed, &table));
        assert_ne!(one, scope(&chain(&["b", "a"]), &table));
        assert_ne!(one, scope(&chain(&["a"]), &table));
        // Case does not matter, as for the bastion.
        assert_eq!(one, scope(&chain(&["A", "b"]), &table));
    }

    #[test]
    fn sqlserver_scopes_name_the_database_and_the_engine() {
        let table = RemoteRelation { schema: "dbo".into(), name: "orders".into(), kind: "table".into() };
        let endpoint = |engine, port, database: &str| Endpoint::from_parts(engine, "writer", "db.example", port, database).unwrap();
        let sales = scope(&endpoint(Engine::SqlServer, 1433, "sales"), &table);
        // The same schema and table in another database of the same server is another table.
        assert_ne!(sales, scope(&endpoint(Engine::SqlServer, 1433, "archive"), &table));
        assert_eq!(sales, scope(&endpoint(Engine::SqlServer, 1433, "sales"), &table));
        // Never the scope of a PostgreSQL or MySQL table with the same address and names.
        assert_ne!(sales, scope(&endpoint(Engine::Postgres, 1433, "sales"), &table));
        assert_ne!(sales, scope(&endpoint(Engine::Mysql, 1433, "sales"), &table));
    }

    #[test]
    fn integer_checkpoints_preserve_the_old_digest_and_uuid_keys_are_type_tagged() {
        assert_eq!(key_digest(&[KeyPart::Integer(i64::MIN), KeyPart::Integer(2)]).hex(), "5d62b444b88a90ea9660f2f5b41630f01de55bf58cc5194f09767d7c742be800");
        let nil = KeyPart::Uuid { uuid: uuid::Uuid::nil() };
        let zero = KeyPart::Integer(0);
        assert_ne!(key_digest(&[nil]), key_digest(&[zero, zero]));
        assert_ne!(key_digest(&[zero, nil]), key_digest(&[nil, zero]));
        assert_eq!(key_digest(&[KeyPart::Integer(-1), nil]).hex(), "0b8638a24279c51e6a0645b89f954221ae4cc3b600ef01e48e0dc4be92dc7466");
        let unsigned_zero = KeyPart::Unsigned { unsigned: 0 };
        assert_ne!(key_digest(&[zero, unsigned_zero]), key_digest(&[zero, zero]));
        assert_ne!(key_digest(&[zero, unsigned_zero]), key_digest(&[zero, nil]));
    }
}
