//! Stream the companion's server export into a caller-owned unpublished writer.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

use database::{ExportFormat, QueryCancellation};

use super::super::profiles::CatalogTransaction;
use super::{
    BrowseRequest, Endpoint, Engine, MAX_CA_BYTES, MAX_SQL_BYTES, ProbeError, RemoteRelation, Request, SshIssue, driver_path, protocol, recovery_cancel,
    send_request, terminate, valid_relation, wait, wire_parameters,
};

use crate::workbench::database_glue::sql_parameters::Values;

const MAGIC: &[u8; 8] = b"CYDBEXP1";
const BACKUP_MAGIC: &[u8; 8] = b"CYDBBKP1";
const POSTGRES_BACKUP_OPERATION: &str = "native-postgres-backup";
const MYSQL_BACKUP_OPERATION: &str = "native-mysql-backup";
const BACKUP_MAX_BYTES: usize = 512 * 1024 * 1024;
const BACKUP_TIMEOUT: Duration = Duration::from_secs(305);
const BACKUP_NO_TOOLS_EXIT: i32 = 21;
const BACKUP_TOO_LARGE_EXIT: i32 = 22;
const BACKUP_UNSUPPORTED_EXIT: i32 = 23;
const BACKUP_VERIFICATION_EXIT: i32 = 25;
const BACKUP_SETUP_EXIT: i32 = 26;
const BACKUP_TIMEOUT_EXIT: i32 = 27;
const EXPORT_TIME_ZONE_EXIT: i32 = 24;
const MAX_FRAME: usize = 65_536;
const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_ROWS: usize = 100_000;
const TIMEOUT: Duration = Duration::from_secs(90);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Clone, Copy)]
pub(in super::super) enum ExportSource<'a> {
    Query(&'a str),
    BoundQuery { sql: &'a str, values: &'a Values },
    Relation { relation: &'a RemoteRelation, browse: &'a BrowseRequest },
}

/// Write a vetted stream to an unpublished destination. The caller may
/// publish the bytes only when the driver exits successfully with a receipt.
pub(in super::super) fn export(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    source: ExportSource<'_>,
    format: ExportFormat,
    writer: &mut dyn Write,
    cancellation: &QueryCancellation,
) -> Result<usize, ProbeError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    if ca.is_some_and(|ca| ca.len() > MAX_CA_BYTES || ca.trim().is_empty()) {
        return Err(ProbeError::Rejected);
    }
    let unpaged;
    let source = match source {
        ExportSource::Relation { relation, browse } => {
            unpaged = BrowseRequest { page: 0, ..browse.clone() };
            ExportSource::Relation { relation, browse: &unpaged }
        }
        query => query,
    };
    let request = export_request(&endpoint, &password, ca, source, format)?;
    run_with_export_driver(&driver_path()?, request, cancellation, TIMEOUT, writer, None)
}

/// Stream a verified server backup into an unpublished file.
/// A catalog transaction, when supplied, pins the profile until stdin closes.
pub(in super::super) fn backup_server(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    writer: &mut dyn Write,
    cancellation: &QueryCancellation,
    transaction: Option<CatalogTransaction>,
) -> Result<usize, ProbeError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    let request = backup_request(&endpoint, &password, ca)?;
    run_with_export_driver(&driver_path()?, request, cancellation, BACKUP_TIMEOUT, writer, transaction)
}

fn backup_request<'a>(endpoint: &'a Endpoint, password: &'a str, ca: Option<&'a str>) -> Result<Request<'a>, ProbeError> {
    if endpoint.ssh_bastion().is_some() || ca.is_some_and(|ca| ca.len() > MAX_CA_BYTES || ca.trim().is_empty()) {
        return Err(ProbeError::Rejected);
    }
    let operation = match endpoint.engine {
        Engine::Postgres => POSTGRES_BACKUP_OPERATION,
        Engine::Mysql => MYSQL_BACKUP_OPERATION,
        Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => {
            return Err(ProbeError::BackupUnsupported);
        }
    };
    Ok(Request::new(operation, endpoint, password, ca, None))
}

fn export_request<'a>(
    endpoint: &'a Endpoint,
    password: &'a str,
    ca: Option<&'a str>,
    source: ExportSource<'a>,
    format: ExportFormat,
) -> Result<Request<'a>, ProbeError> {
    let sql_server = endpoint.engine == Engine::SqlServer;
    let operation = match format {
        ExportFormat::Csv => "native-export-csv",
        ExportFormat::JsonLines => "native-export-jsonl",
    };
    match source {
        ExportSource::Relation { relation, browse } if (!sql_server || relation.kind == "table") && valid_relation(endpoint.engine, relation) => {
            let mut request = Request::new(operation, endpoint, password, ca, Some(relation));
            request.browse = browse.has_rules().then_some(browse);
            Ok(request)
        }
        ExportSource::Query(sql) | ExportSource::BoundQuery { sql, .. } if sql.len() <= MAX_SQL_BYTES && !sql.trim().is_empty() && !sql.contains('\0') => {
            let mut request = Request::new(operation, endpoint, password, ca, None);
            request.sql = Some(sql);
            if let ExportSource::BoundQuery { values, .. } = source {
                request.parameters = Some(wire_parameters(values)?);
            }
            Ok(request)
        }
        _ => Err(ProbeError::Rejected),
    }
}

enum Frame {
    Data(Box<[u8]>),
    Finished(Result<usize, ProbeError>),
    NoBackupStream,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum StreamKind {
    Export,
    Backup,
}

fn run_with_export_driver(
    path: &Path,
    request: Request<'_>,
    cancellation: &QueryCancellation,
    timeout: Duration,
    writer: &mut dyn Write,
    transaction: Option<CatalogTransaction>,
) -> Result<usize, ProbeError> {
    request.validate_wire()?;
    // The stream has no typed error reply, so a run through a master that is gone fails only generically; the master
    // is checked afterwards, so the connection is still marked for a new SSH sign-in.
    let master = request.source.ssh_master.cloned();
    let deadline = Instant::now() + timeout;
    check_running(cancellation, deadline)?;
    let kind = if matches!(request.operation, POSTGRES_BACKUP_OPERATION | MYSQL_BACKUP_OPERATION) { StreamKind::Backup } else { StreamKind::Export };
    let needs_event = kind == StreamKind::Backup || cfg!(windows) && request.source.engine == "sqlserver" && request.source.read_only;
    let event = needs_event.then(recovery_cancel::Event::new).transpose()?;
    let mut child = protocol::start_driver_with_event(path, request.operation, cancellation, deadline, event.as_ref())?;

    let result = std::thread::scope(|scope| {
        let stdin = child.stdin.take().ok_or(ProbeError::DriverFailed)?;
        let stdout = child.stdout.take().ok_or(ProbeError::DriverFailed)?;
        let send = scope.spawn(move || {
            if kind == StreamKind::Backup && cancellation.is_cancelled() {
                return Err(ProbeError::Cancelled);
            }
            let result = send_request(stdin, &request);
            drop(transaction);
            result
        });
        // Keep the output writer on the caller's thread. Only one decoded
        // frame can queue up while that writer is busy.
        let (sender, receiver) = sync_channel(1);
        scope.spawn(move || {
            let mut output = BufReader::new(stdout);
            if kind == StreamKind::Backup && output.fill_buf().is_ok_and(|bytes| bytes.is_empty()) {
                let _ = sender.send(Frame::NoBackupStream);
                return;
            }
            let result = read_stream(&mut output, kind, |chunk| sender.send(Frame::Data(chunk.into())).map_err(|_| ProbeError::DriverFailed));
            let _ = sender.send(Frame::Finished(result));
        });
        let receipt = (|| {
            let stream = receive_stream(receiver, writer, cancellation, deadline);
            if kind == StreamKind::Export && matches!(stream, Err(ProbeError::InvalidResponse)) {
                // A rejected export ends without a success trailer. Check for a
                // typed exit without waiting on a companion with a broken stream.
                let exit_deadline = deadline.min(Instant::now() + Duration::from_millis(250));
                if wait(&mut child, || cancellation.is_cancelled(), exit_deadline).is_ok_and(|status| status.code() == Some(EXPORT_TIME_ZONE_EXIT)) {
                    return Err(ProbeError::ExportTimeZoneRequired);
                }
                check_running(cancellation, deadline)?;
            }
            let count = stream?;
            let status = wait(&mut child, || cancellation.is_cancelled(), deadline)?;
            if status.success() {
                send.join().map_err(|_| ProbeError::DriverFailed)??;
                check_running(cancellation, deadline)?;
                count.ok_or(ProbeError::InvalidResponse)
            } else if count.is_none() && kind == StreamKind::Backup {
                match status.code() {
                    Some(BACKUP_NO_TOOLS_EXIT) => Err(ProbeError::BackupToolsUnavailable),
                    Some(BACKUP_TOO_LARGE_EXIT) => Err(ProbeError::BackupTooLarge),
                    Some(BACKUP_UNSUPPORTED_EXIT) => Err(ProbeError::BackupUnsupported),
                    Some(BACKUP_VERIFICATION_EXIT) => Err(ProbeError::BackupVerificationFailed),
                    Some(BACKUP_SETUP_EXIT) => Err(ProbeError::BackupSetupFailed),
                    Some(BACKUP_TIMEOUT_EXIT) => Err(ProbeError::TimedOut),
                    _ => Err(ProbeError::DriverFailed),
                }
            } else {
                Err(ProbeError::DriverFailed)
            }
        })();
        if let Err(error) = &receipt {
            recovery_cancel::terminate_recovery(&mut child, event.as_ref(), error);
        }
        receipt
    });
    // Also reap the companion if one of the initial pipes was unavailable.
    if result.is_err() && child.try_wait().ok().flatten().is_none() {
        terminate(&mut child);
    }
    match (result, master) {
        (Err(error), Some(master)) if !matches!(error, ProbeError::Cancelled) && master.confirm_lost(path) => Err(ProbeError::Ssh(SshIssue::MasterUnavailable)),
        (result, _) => result,
    }
}

fn receive_stream(receiver: Receiver<Frame>, writer: &mut dyn Write, cancellation: &QueryCancellation, deadline: Instant) -> Result<Option<usize>, ProbeError> {
    loop {
        let remaining = check_running(cancellation, deadline)?;
        match receiver.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok(Frame::Data(chunk)) => {
                check_running(cancellation, deadline)?;
                writer.write_all(&chunk).map_err(|_| ProbeError::OutputFailed)?;
            }
            Ok(Frame::Finished(result)) => {
                check_running(cancellation, deadline)?;
                return result.map(Some);
            }
            Ok(Frame::NoBackupStream) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(ProbeError::DriverFailed),
        }
    }
}

fn check_running(cancellation: &QueryCancellation, deadline: Instant) -> Result<Duration, ProbeError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() { Err(ProbeError::TimedOut) } else { Ok(remaining) }
}

fn read_stream(input: &mut impl Read, kind: StreamKind, mut chunk: impl FnMut(&[u8]) -> Result<(), ProbeError>) -> Result<usize, ProbeError> {
    let (magic, byte_limit) = match kind {
        StreamKind::Export => (MAGIC, MAX_BYTES),
        StreamKind::Backup => (BACKUP_MAGIC, BACKUP_MAX_BYTES),
    };
    let mut header = [0; MAGIC.len()];
    read_exact(input, &mut header)?;
    if &header != magic {
        return Err(ProbeError::InvalidResponse);
    }
    let mut bytes = 0;
    let mut buffer = [0; MAX_FRAME];
    loop {
        let len = read_u32(input)?;
        if len == 0 {
            break;
        }
        if len > MAX_FRAME || bytes + len > byte_limit {
            return Err(ProbeError::InvalidResponse);
        }
        bytes += len;
        let frame = &mut buffer[..len];
        read_exact(input, frame)?;
        chunk(frame)?;
    }
    let count = read_u32(input)?;
    if match kind {
        StreamKind::Export => count > MAX_ROWS,
        StreamKind::Backup => count == 0 || count != bytes,
    } {
        return Err(ProbeError::InvalidResponse);
    }
    match input.read_exact(&mut [0]) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(count),
        Ok(()) => Err(ProbeError::InvalidResponse),
        Err(_) => Err(ProbeError::DriverFailed),
    }
}

fn read_u32(input: &mut impl Read) -> Result<usize, ProbeError> {
    let mut bytes = [0; 4];
    read_exact(input, &mut bytes)?;
    Ok(u32::from_be_bytes(bytes) as usize)
}

fn read_exact(input: &mut impl Read, buffer: &mut [u8]) -> Result<(), ProbeError> {
    input.read_exact(buffer).map_err(|error| if error.kind() == io::ErrorKind::UnexpectedEof { ProbeError::InvalidResponse } else { ProbeError::DriverFailed })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::super::{BrowseFilter, BrowseSort, Engine};
    use super::*;

    fn read_export(input: &mut impl Read, chunk: impl FnMut(&[u8]) -> Result<(), ProbeError>) -> Result<usize, ProbeError> {
        read_stream(input, StreamKind::Export, chunk)
    }

    fn stream(chunks: &[&[u8]], rows: u32) -> Vec<u8> {
        framed(MAGIC, chunks, rows)
    }

    fn framed(magic: &[u8; 8], chunks: &[&[u8]], count: u32) -> Vec<u8> {
        let mut bytes = magic.to_vec();
        for chunk in chunks {
            bytes.extend((chunk.len() as u32).to_be_bytes());
            bytes.extend_from_slice(chunk);
        }
        bytes.extend([0; 4]);
        bytes.extend(count.to_be_bytes());
        bytes
    }

    #[test]
    fn server_export_stream_accepts_fragmented_payload_and_empty_result() {
        let body = stream(&[b"a,b\n", b"1,2\n", b"3,4\n"], 2);
        let mut output = Vec::new();
        assert_eq!(
            read_export(&mut Cursor::new(body), |chunk| {
                output.extend_from_slice(chunk);
                Ok(())
            }),
            Ok(2)
        );
        assert_eq!(output, b"a,b\n1,2\n3,4\n");
        assert_eq!(read_export(&mut Cursor::new(stream(&[], 0)), |_| panic!("unexpected data")), Ok(0));
    }

    #[test]
    fn server_export_stream_requires_magic_bounds_footer_and_eof() {
        let valid = stream(&[b"something"], 1);
        let mut extra = valid.clone();
        extra.push(0);
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        let mut large_frame = MAGIC.to_vec();
        large_frame.extend(((MAX_FRAME + 1) as u32).to_be_bytes());
        let bad_count = stream(&[], (MAX_ROWS + 1) as u32);
        for invalid in [extra, bad_magic, large_frame, bad_count] {
            assert_eq!(read_export(&mut Cursor::new(invalid), |_| Ok(())), Err(ProbeError::InvalidResponse));
        }
        for prefix in 0..valid.len() {
            assert_eq!(read_export(&mut Cursor::new(&valid[..prefix]), |_| Ok(())), Err(ProbeError::InvalidResponse));
        }
    }

    #[test]
    fn server_export_stream_caps_total_payload() {
        let mut frame = vec![0; MAX_FRAME + 4];
        frame[..4].copy_from_slice(&(MAX_FRAME as u32).to_be_bytes());
        // Synthesize 128 MiB plus another frame without allocating the whole payload.
        let mut size = 0;
        let mut offset = 0;
        let mut input = Cursor::new(MAGIC.as_slice()).chain(RepeatingFrame { frame: &frame, offset: &mut offset });
        let result = read_export(&mut input, |chunk| {
            size += chunk.len();
            Ok(())
        });
        assert_eq!(result, Err(ProbeError::InvalidResponse));
        assert_eq!(size, MAX_BYTES);
    }

    struct RepeatingFrame<'a> {
        frame: &'a [u8],
        offset: &'a mut usize,
    }

    impl Read for RepeatingFrame<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let available = &self.frame[*self.offset..];
            let n = output.len().min(available.len());
            output[..n].copy_from_slice(&available[..n]);
            *self.offset = (*self.offset + n) % self.frame.len();
            Ok(n)
        }
    }

    fn endpoint() -> Endpoint {
        Endpoint::parse_for(Engine::Postgres, "reader@localhost:5432 fixture").unwrap()
    }

    /// ClickHouse exports tables, views, materialized views and dictionaries with the grid's rules, and query results,
    /// through the same builder; backups are refused.
    #[test]
    fn clickhouse_export_requests_pass_its_wire_check() {
        let endpoint = Endpoint::parse_for(Engine::ClickHouse, "reader@localhost:8443 default").unwrap();
        let browse = BrowseRequest {
            filters: vec![BrowseFilter { column: "name".into(), value: "bir".into() }],
            sorts: vec![BrowseSort { column: "price".into(), descending: true }],
            search: Some("ok".into()),
            ..BrowseRequest::default()
        };
        for kind in ["table", "view", "materialized view", "dictionary"] {
            let relation = RemoteRelation { schema: "app".into(), name: "items".into(), kind: kind.into() };
            for format in [ExportFormat::Csv, ExportFormat::JsonLines] {
                for browse in [&browse, &BrowseRequest::default()] {
                    let request =
                        export_request(&endpoint, "fixture-secret", Some("fixture CA"), ExportSource::Relation { relation: &relation, browse }, format)
                            .unwrap();
                    assert_eq!(request.validate_wire(), Ok(()), "{kind}");
                }
            }
        }
        let values = std::collections::BTreeMap::from([("key".into(), database::SqlParameter::Text("bir".into()))]);
        for source in [ExportSource::Query("SELECT 1"), ExportSource::BoundQuery { sql: "SELECT id FROM items WHERE name = {{key}}", values: &values }] {
            let request = export_request(&endpoint, "fixture-secret", None, source, ExportFormat::Csv).unwrap();
            assert_eq!(request.validate_wire(), Ok(()));
        }
        assert_eq!(backup_request(&endpoint, "fixture-secret", None).err(), Some(ProbeError::BackupUnsupported));
    }

    /// DuckDB exports tables and views with the grid's rules, and query results, through the same builder, with no
    /// password or CA; backups are refused.
    #[test]
    fn duckdb_export_requests_pass_its_wire_check() {
        let endpoint = Endpoint::duckdb(std::path::Path::new("/data/shop.duckdb")).unwrap();
        let browse = BrowseRequest {
            filters: vec![BrowseFilter { column: "name".into(), value: "bir".into() }],
            sorts: vec![BrowseSort { column: "big".into(), descending: true }],
            search: Some("ok".into()),
            ..BrowseRequest::default()
        };
        for kind in ["table", "view"] {
            let relation = RemoteRelation { schema: "main".into(), name: "items".into(), kind: kind.into() };
            for format in [ExportFormat::Csv, ExportFormat::JsonLines] {
                for browse in [&browse, &BrowseRequest::default()] {
                    let request = export_request(&endpoint, "", None, ExportSource::Relation { relation: &relation, browse }, format).unwrap();
                    assert_eq!(request.validate_wire(), Ok(()), "{kind}");
                }
            }
        }
        let values = std::collections::BTreeMap::from([("key".into(), database::SqlParameter::Text("bir".into()))]);
        for source in [ExportSource::Query("SELECT 1"), ExportSource::BoundQuery { sql: "SELECT id FROM items WHERE name = {{key}}", values: &values }] {
            let request = export_request(&endpoint, "", None, source, ExportFormat::Csv).unwrap();
            assert_eq!(request.validate_wire(), Ok(()));
        }
        assert_eq!(backup_request(&endpoint, "", None).err(), Some(ProbeError::BackupUnsupported));
        assert!(super::super::super::remote_export::exports_every_relation(Engine::DuckDb));
    }

    /// CockroachDB exports tables, views and materialized views with the grid's rules, and query results, through the
    /// same builder; backups are refused.
    #[test]
    fn cockroach_export_requests_pass_its_wire_check() {
        let endpoint = Endpoint::parse_for(Engine::Cockroach, "reader@localhost:26257 app").unwrap();
        let browse = BrowseRequest {
            filters: vec![BrowseFilter { column: "name".into(), value: "bir".into() }],
            sorts: vec![BrowseSort { column: "price".into(), descending: true }],
            search: Some("ok".into()),
            ..BrowseRequest::default()
        };
        for kind in ["table", "view", "materialized view"] {
            let relation = RemoteRelation { schema: "public".into(), name: "items".into(), kind: kind.into() };
            for format in [ExportFormat::Csv, ExportFormat::JsonLines] {
                for browse in [&browse, &BrowseRequest::default()] {
                    let request =
                        export_request(&endpoint, "fixture-secret", Some("fixture CA"), ExportSource::Relation { relation: &relation, browse }, format)
                            .unwrap();
                    assert_eq!(request.validate_wire(), Ok(()), "{kind}");
                }
            }
        }
        let values = std::collections::BTreeMap::from([("key".into(), database::SqlParameter::Text("bir".into()))]);
        for source in [ExportSource::Query("SELECT 1"), ExportSource::BoundQuery { sql: "SELECT id FROM items WHERE name = {{key}}", values: &values }] {
            let request = export_request(&endpoint, "fixture-secret", None, source, ExportFormat::Csv).unwrap();
            assert_eq!(request.validate_wire(), Ok(()));
        }
        assert_eq!(backup_request(&endpoint, "fixture-secret", None).err(), Some(ProbeError::BackupUnsupported));
    }

    #[test]
    fn server_export_requests_contain_only_read_only_source_and_selected_input() {
        let endpoint = endpoint();
        let browse = BrowseRequest {
            filters: vec![BrowseFilter { column: "name".into(), value: "a_%".into() }],
            sorts: vec![BrowseSort { column: "id".into(), descending: true }],
            page: 0,
            search: Some("search%_".into()),
            ..BrowseRequest::default()
        };
        let relation = RemoteRelation { schema: "Odd.name".into(), name: "a\"b".into(), kind: "table".into() };
        let source = ExportSource::Relation { relation: &relation, browse: &browse };
        let request = export_request(&endpoint, "fixture-secret", None, source, ExportFormat::Csv).unwrap();
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["operation"], "native-export-csv");
        assert_eq!(value["object"]["schema"], "Odd.name");
        assert_eq!(value["browse"]["page"], 0);
        assert_eq!(value["browse"]["search"], "search%_");
        assert_eq!(value["browse"]["filters"][0]["value"], "a_%");
        assert_eq!(value["browse"]["sorts"][0]["descending"], true);
        assert_eq!(value["source"]["read_only"], true);
        assert!(value.get("sql").is_none() && value.get("transfer").is_none());

        let request = export_request(&endpoint, "fixture-secret", None, ExportSource::Query("SELECT 2"), ExportFormat::JsonLines).unwrap();
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["operation"], "native-export-jsonl");
        assert_eq!(value["sql"], "SELECT 2");
        assert!(value.get("object").is_none() && value.get("browse").is_none() && value.get("transfer").is_none() && value.get("parameters").is_none());

        let values = Values::from([
            ("item".into(), database::SqlParameter::Text("quoted; 'value'".into())),
            ("whole".into(), database::SqlParameter::Integer(i64::MIN)),
            ("fraction".into(), database::SqlParameter::Real(1e-200)),
            ("truth".into(), database::SqlParameter::Boolean(false)),
            ("missing".into(), database::SqlParameter::Null),
        ]);
        let sql = "SELECT {{item}}, {{whole}}, {{fraction}}, {{truth}}, {{missing}}";
        let source = ExportSource::BoundQuery { sql, values: &values };
        let request = export_request(&endpoint, "fixture-secret", None, source, ExportFormat::Csv).unwrap();
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["sql"], sql);
        assert_eq!(value["source"]["read_only"], true);
        assert_eq!(
            value["parameters"],
            serde_json::json!({
                "item": {"kind":"text","text":"quoted; 'value'"},
                "whole": {"kind":"integer","text":"-9223372036854775808"},
                "fraction": {"kind":"real","text":"1e-200"},
                "truth": {"kind":"boolean","text":"false"},
                "missing": {"kind":"null"}
            }),
        );
        let nonfinite = Values::from([("fraction".into(), database::SqlParameter::Real(f64::INFINITY))]);
        let source = ExportSource::BoundQuery { sql: "SELECT {{fraction}}", values: &nonfinite };
        assert!(matches!(export_request(&endpoint, "fixture-secret", None, source, ExportFormat::Csv), Err(ProbeError::Rejected)));
        assert!(value.get("object").is_none() && value.get("browse").is_none() && value.get("transfer").is_none());
    }

    #[test]
    fn sql_server_bound_query_exports_preserve_sql_and_typed_values() {
        let endpoint = Endpoint::parse_for(Engine::SqlServer, "reader@localhost:1433 fixture").unwrap();
        let sql = "SELECT [id] FROM [fixture].[events] WHERE [id] >= {{minimum}}";
        let values = Values::from([("minimum".into(), database::SqlParameter::Integer(2))]);
        for (format, operation) in [(ExportFormat::Csv, "native-export-csv"), (ExportFormat::JsonLines, "native-export-jsonl")] {
            let source = ExportSource::BoundQuery { sql, values: &values };
            let request = export_request(&endpoint, "fixture-only", None, source, format).unwrap();
            let mut bytes = Vec::new();
            send_request(&mut bytes, &request).unwrap();
            let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(wire["operation"], operation);
            assert_eq!(wire["source"]["read_only"], true);
            assert_eq!(wire["sql"], sql);
            assert_eq!(wire["parameters"], serde_json::json!({"minimum":{"kind":"integer","text":"2"}}));
            assert!(wire.get("object").is_none() && wire.get("browse").is_none() && wire.get("sql_span").is_none());
        }
    }

    #[test]
    fn backup_stream_requires_the_exact_nonzero_byte_count_and_eof() {
        let archive = b"PGDMP data";
        let fragments: &[&[u8]] = &[&archive[..1], &archive[1..]];
        let good = framed(BACKUP_MAGIC, fragments, archive.len() as u32);
        let mut copied = Vec::new();
        assert_eq!(
            read_stream(&mut Cursor::new(&good), StreamKind::Backup, |chunk| {
                copied.extend_from_slice(chunk);
                Ok(())
            }),
            Ok(archive.len()),
        );
        assert_eq!(copied, archive);
        let mut trailing = good;
        trailing.push(0);
        for invalid in [trailing, framed(MAGIC, fragments, archive.len() as u32), framed(BACKUP_MAGIC, fragments, 1), framed(BACKUP_MAGIC, &[], 0)] {
            assert_eq!(read_stream(&mut Cursor::new(invalid), StreamKind::Backup, |_| Ok(())), Err(ProbeError::InvalidResponse));
        }
    }

    #[test]
    fn backup_request_accepts_only_direct_server_read_only_scope() {
        let endpoint = endpoint();
        let request = backup_request(&endpoint, "fixture", None).unwrap();
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["operation"], POSTGRES_BACKUP_OPERATION);
        assert_eq!(value["source"]["read_only"], true);
        assert_eq!(value.as_object().unwrap().len(), 2);
        let tunnel = endpoint.with_ssh_bastion(Some("fixture-route")).unwrap();
        assert!(matches!(backup_request(&tunnel, "fixture", None), Err(ProbeError::Rejected)));
        let mysql = Endpoint::parse_for(Engine::Mysql, "reader@localhost:3306 fixture").unwrap();
        assert_eq!(backup_request(&mysql, "fixture", None).unwrap().operation, MYSQL_BACKUP_OPERATION);
    }

    #[cfg(unix)]
    fn driver_fixture(before_banner: &str, body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("driver");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ \"$1\" = --native-protocol=32 ] || exit 1\n{before_banner}\nprintf 'dataflect-database-driver native-protocol=32\\n'\n{body}\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        (directory, script)
    }

    #[cfg(unix)]
    #[test]
    fn server_export_runner_checks_process_exit_after_the_complete_stream() {
        let endpoint = endpoint();
        let body = r#"
bundle="${0%/*}"
/bin/cat > "$bundle/request.json"
/bin/cat "$bundle/fixture.bin"
exit "$(/bin/cat "$bundle/status")"
"#;
        let (directory, script) = driver_fixture("", body);
        std::fs::write(directory.path().join("fixture.bin"), stream(&[b"a\n", b"1\n"], 1)).unwrap();
        let request = || export_request(&endpoint, "fixture-secret", None, ExportSource::Query("SELECT 1"), ExportFormat::Csv).unwrap();
        let mut output = Vec::new();
        let token = QueryCancellation::default();
        std::fs::write(directory.path().join("status"), b"0").unwrap();
        assert_eq!(run_with_export_driver(&script, request(), &token, Duration::from_secs(2), &mut output, None), Ok(1));
        assert_eq!(output, b"a\n1\n");
        let sent: serde_json::Value = serde_json::from_slice(&std::fs::read(directory.path().join("request.json")).unwrap()).unwrap();
        assert_eq!(sent["sql"], "SELECT 1");
        assert!(sent.get("transfer").is_none());
        output.clear();
        std::fs::write(directory.path().join("status"), b"7").unwrap();
        assert_eq!(run_with_export_driver(&script, request(), &token, Duration::from_secs(2), &mut output, None), Err(ProbeError::DriverFailed));
    }

    #[cfg(unix)]
    #[test]
    fn sql_server_export_cancelled_after_a_frame_leaves_destination_safe_and_can_retry() {
        use std::fs;

        use crate::workbench::database_glue::export_file::{PublishError, publish_export};

        struct CancelAfterFrame<'a> {
            output: &'a mut dyn Write,
            cancellation: &'a QueryCancellation,
            competing_path: Option<&'a Path>,
            bytes_written: usize,
        }

        impl Write for CancelAfterFrame<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.output.write_all(bytes)?;
                self.output.flush()?;
                self.bytes_written += bytes.len();
                if let Some(path) = self.competing_path {
                    fs::write(path, b"another export's original bytes")?;
                }
                self.cancellation.cancel();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.output.flush()
            }
        }

        let body = r#"
bundle="${0%/*}"
[ "$2" = native-export-csv ] || exit 1
request=$(/bin/cat)
case "$request" in *'"engine":"sqlserver"'*'"read_only":true'*) ;; *) exit 1 ;; esac
if [ -f "$bundle/complete" ]; then
  exec /bin/cat "$bundle/stream.bin"
fi
trap 'exit 0' TERM
/bin/cat "$bundle/first-frame.bin"
tick=0
while [ "$tick" -lt 250 ]; do
  /bin/sleep 0.02
  tick=$((tick + 1))
done
exit 1
"#;
        let (fixture, script) = driver_fixture("", body);
        let first = b"id\n1\n";
        let mut prefix = stream(&[first], 1);
        prefix.truncate(prefix.len() - 8);
        fs::write(fixture.path().join("first-frame.bin"), prefix).unwrap();
        fs::write(fixture.path().join("stream.bin"), stream(&[first, b"2\n"], 2)).unwrap();
        let destination = tempfile::tempdir().unwrap();
        let absent = destination.path().join("retry.csv");
        let competing = destination.path().join("competing.csv");
        let endpoint = Endpoint::parse_for(Engine::SqlServer, "reader@localhost:1433 fixture").unwrap();
        let request = || {
            export_request(&endpoint, "fixture-only", None, ExportSource::Query("SELECT [id] FROM [fixture].[events] ORDER BY [id]"), ExportFormat::Csv)
                .unwrap()
        };

        for (path, competing_path) in [(&absent, None), (&competing, Some(competing.as_path()))] {
            let cancellation = QueryCancellation::default();
            let result = publish_export(path, &cancellation, |output| {
                let mut writer = CancelAfterFrame { output, cancellation: &cancellation, competing_path, bytes_written: 0 };
                let result = run_with_export_driver(&script, request(), &cancellation, Duration::from_secs(3), &mut writer, None);
                assert_eq!(writer.bytes_written, first.len(), "a frame must reach the staging writer before cancellation");
                result
            });
            assert!(matches!(result, Err(PublishError::Producer(ProbeError::Cancelled))));
        }
        assert!(!absent.exists());
        assert_eq!(fs::read(&competing).unwrap(), b"another export's original bytes");
        assert_eq!(fs::read_dir(destination.path()).unwrap().count(), 1, "no abandoned partial output");

        fs::write(fixture.path().join("complete"), b"").unwrap();
        let cancellation = QueryCancellation::default();
        let rows =
            publish_export(&absent, &cancellation, |output| run_with_export_driver(&script, request(), &cancellation, Duration::from_secs(3), output, None))
                .unwrap();
        assert_eq!(rows, 2);
        assert_eq!(fs::read(absent).unwrap(), b"id\n1\n2\n");
        assert_eq!(fs::read(competing).unwrap(), b"another export's original bytes");
        assert_eq!(fs::read_dir(destination.path()).unwrap().count(), 2, "only the two final paths remain");
    }

    #[cfg(unix)]
    #[test]
    fn server_export_stream_reports_the_missing_fixed_time_zone() {
        let endpoint = Endpoint::parse_for(Engine::Mysql, "reader@localhost:3306 fixture").unwrap();
        let request = || export_request(&endpoint, "fixture", None, ExportSource::Query("SELECT instant FROM items"), ExportFormat::Csv).unwrap();
        let token = QueryCancellation::default();
        for exit in [EXPORT_TIME_ZONE_EXIT, 1] {
            let (_directory, script) = driver_fixture("", &format!("/bin/cat >/dev/null; printf 'CYDBEXP1'; exit {exit}"));
            let expected = if exit == EXPORT_TIME_ZONE_EXIT { ProbeError::ExportTimeZoneRequired } else { ProbeError::InvalidResponse };
            assert_eq!(run_with_export_driver(&script, request(), &token, Duration::from_secs(2), &mut io::sink(), None), Err(expected));
        }
    }

    #[cfg(unix)]
    #[test]
    fn backup_runner_decodes_only_known_empty_failure_statuses() {
        let endpoint = endpoint();
        let request = || backup_request(&endpoint, "", None).unwrap();
        let token = QueryCancellation::default();
        for (exit, error) in [
            (21, ProbeError::BackupToolsUnavailable),
            (22, ProbeError::BackupTooLarge),
            (23, ProbeError::BackupUnsupported),
            (25, ProbeError::BackupVerificationFailed),
            (26, ProbeError::BackupSetupFailed),
            (27, ProbeError::TimedOut),
            (1, ProbeError::DriverFailed),
            (0, ProbeError::InvalidResponse),
        ] {
            let (_directory, script) = driver_fixture("", &format!("/bin/cat >/dev/null; exit {exit}"));
            assert_eq!(run_with_export_driver(&script, request(), &token, Duration::from_secs(2), &mut io::sink(), None), Err(error));
        }
    }

    #[cfg(unix)]
    #[test]
    fn backup_runner_releases_catalog_after_dispatch_before_streaming() {
        let (directory, script) = driver_fixture(
            r#"
bundle="${0%/*}"
: > "$bundle/started"
while [ ! -f "$bundle/handshake" ]; do /bin/sleep 0.01; done
"#,
            r#"
/bin/cat > "$bundle/request.json"
: > "$bundle/dispatched"
while [ ! -f "$bundle/unlocked" ]; do /bin/sleep 0.01; done
exec /bin/cat "$bundle/archive"
"#,
        );
        let archive = b"PGDMP test archive";
        std::fs::write(directory.path().join("archive"), framed(BACKUP_MAGIC, &[archive], archive.len() as u32)).unwrap();
        let catalog = super::super::super::profiles::Store::open_for_test(&directory.path().join("profiles")).unwrap();
        let transaction = catalog.transaction().unwrap();
        assert!(catalog.transaction().is_err(), "startup must begin with the profile pinned");
        let endpoint = endpoint();
        let request = backup_request(&endpoint, "fixture", None).unwrap();
        let mut output = Vec::new();
        std::thread::scope(|scope| {
            let observer = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(4);
                while !directory.path().join("started").is_file() {
                    if Instant::now() >= deadline {
                        return Err("companion did not reach the startup gate");
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
                if catalog.transaction().is_ok() {
                    return Err("catalog lock was released before the native handshake");
                }
                std::fs::write(directory.path().join("handshake"), b"").unwrap();
                while Instant::now() < deadline {
                    if directory.path().join("dispatched").is_file()
                        && let Ok(_transaction) = catalog.transaction()
                    {
                        std::fs::write(directory.path().join("unlocked"), b"").unwrap();
                        return Ok(());
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err("catalog remained locked after request dispatch")
            });
            let result = run_with_export_driver(&script, request, &QueryCancellation::default(), Duration::from_secs(5), &mut output, Some(transaction));
            assert_eq!(observer.join().unwrap(), Ok(()));
            assert_eq!(result, Ok(archive.len()));
        });
        assert_eq!(output, archive);
    }

    #[cfg(unix)]
    #[test]
    fn server_export_runner_interrupts_a_silent_child() {
        let endpoint = endpoint();
        let (_directory, script) = driver_fixture("", "exec /bin/sleep 10");
        let request = || export_request(&endpoint, "", None, ExportSource::Query("SELECT 1"), ExportFormat::Csv).unwrap();
        let token = QueryCancellation::default();
        assert_eq!(run_with_export_driver(&script, request(), &token, Duration::from_millis(500), &mut io::sink(), None), Err(ProbeError::TimedOut));

        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(40));
                token.cancel();
            });
            assert_eq!(run_with_export_driver(&script, request(), &token, Duration::from_secs(2), &mut io::sink(), None), Err(ProbeError::Cancelled));
        });
    }
}
