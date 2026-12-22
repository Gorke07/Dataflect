//! `dataflect-database-driver`: the companion process the app starts for every server database operation.
//!
//! The contract with the app (see `crates/app/src/workbench_database_postgres_driver.rs`): the app runs
//! `dataflect-database-driver --native-protocol=32 <operation>` with a cleared environment, writes one JSON request to
//! stdin, and reads the protocol banner and one JSON response from stdout. It cancels with SIGTERM, then kills the
//! process group.
//!
//! It was ported from a Go program (`docs/design/2026-12-17-surucu-rust-tasima.md`) and answers as that program did,
//! byte for byte; request shapes the app never sends get the Go program's refusals.

mod browse;
mod cancel_event;
mod catalog_sql;
mod changes;
mod clickhouse;
mod clickhouse_http;
mod clickhouse_values;
mod cockroach;
mod data;
mod data_scan;
mod diagnosis;
mod duckdb;
mod duckdb_file;
mod duckdb_values;
mod export;
mod go_text;
mod identity;
mod import;
mod import_values;
mod issue;
mod json;
mod migration;
mod mongo;
mod mongo_bson;
mod mongo_console;
mod mysql;
mod mysql_catalog;
mod mysql_changes;
mod mysql_data;
mod mysql_export;
mod mysql_migration;
mod mysql_schema;
mod mysql_sql_write;
mod parameters;
mod policy;
mod postgres;
mod recovery;
mod redis;
mod redis_command;
mod redis_resp;
mod request;
mod schema;
mod script;
mod source;
mod spans;
mod sql_catalog;
mod sql_check;
mod sql_write;
mod sqlserver;
mod sqlserver_data;
mod sqlserver_edit;
mod sqlserver_export;
mod sqlserver_import;
mod sqlserver_migration;
mod sqlserver_schema;
mod sqlserver_select;
mod sqlserver_sql_write;
mod ssh;
mod ssh_askpass;
mod ssh_host_key;
mod ssh_master;
mod structure;
mod tds;
mod timescale;
mod tls;
mod transfer;
mod values;
#[cfg(windows)]
mod win;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::process::ExitCode;

use request::Request;

/// The protocol version shared with the app. Version 32 adds native SQL Server foreign-key diagrams.
const NATIVE_PROTOCOL_VERSION: &str = "32";
const CAPABILITIES_ARGUMENT: &str = "--capabilities";
const NATIVE_PROTOCOL_PREFIX: &str = "--native-protocol";
/// The largest request an operation answered here reads, as the Go driver's default.
const REQUEST_LIMIT: usize = 512 * 1024;
fn capabilities_reply() -> String {
    format!("{{\"component\":\"dataflect-database-driver\",\"native_protocol\":{NATIVE_PROTOCOL_VERSION}}}\n")
}

fn native_protocol_flag() -> String {
    format!("{NATIVE_PROTOCOL_PREFIX}={NATIVE_PROTOCOL_VERSION}")
}

fn native_protocol_banner() -> String {
    format!("dataflect-database-driver native-protocol={NATIVE_PROTOCOL_VERSION}\n")
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let first = args.first().and_then(|arg| arg.to_str());
    // OpenSSH runs this mode as `KnownHostsCommand` on every hop: it records the presented key and prints nothing.
    if first == Some(ssh_host_key::REPORT_ARGUMENT) {
        return ssh_host_key::report(&args);
    }
    // OpenSSH runs this mode as `SSH_ASKPASS` for a hop that signs in with a password: only this driver sets its
    // variables, in the environment of the clients it starts, and the app starts the driver with a cleared one.
    if let Some(code) = ssh_askpass::askpass_mode(&args) {
        return code;
    }
    if first.is_some_and(|first| first.starts_with(CAPABILITIES_ARGUMENT)) {
        return capabilities(&args);
    }
    if first.is_some_and(|first| first.starts_with("--check-database-write-policy")) {
        return policy::diagnostic(&args);
    }
    if first.is_some_and(|first| first.starts_with("--check-database-recovery-tools")) {
        return recovery::tools_diagnostic(&args);
    }
    // A native invocation is the flag and one operation name; anything else that starts with the prefix fails.
    let operation = match (first, args.get(1).and_then(|arg| arg.to_str())) {
        (Some(flag), Some(operation)) if args.len() == 2 && flag == native_protocol_flag() && native_operation_name(operation) => operation,
        _ if first.is_some_and(|first| first.starts_with(NATIVE_PROTOCOL_PREFIX)) || args.iter().any(|arg| arg.to_str().is_none()) => {
            return ExitCode::FAILURE;
        }
        // The app always uses the native protocol. The Go build's older invocations are not kept: they are refused
        // as Go refuses a request it cannot read.
        _ => {
            let first = first.unwrap_or_default();
            let export = first == "native-export-csv" || first == "native-export-jsonl";
            let recovery = [recovery::BACKUP, recovery::RESTORE, recovery::MYSQL_BACKUP, recovery::MYSQL_RESTORE].contains(&first);
            return if export || recovery { ExitCode::FAILURE } else { reply_line(&request::Reply::refusal(first, b"")) };
        }
    };
    // PostgreSQL backups and restores read their own input after the banner.
    if [recovery::BACKUP, recovery::RESTORE, recovery::MYSQL_BACKUP, recovery::MYSQL_RESTORE].contains(&operation) {
        return recovery::run_command(operation, native_protocol_banner().as_bytes());
    }
    // A SQL Server edit request is always answered here: every request it cannot use is `invalid_request`.
    if operation == sqlserver_edit::REVIEW || operation == sqlserver_edit::APPLY {
        return sqlserver_edit(operation);
    }
    // An SSH master's start, check, stop or sweep (stage 2 of the SSH password design): its own request and reply.
    if ssh_master::operation(operation) {
        return ssh_master_command(operation);
    }
    if !request::answered_here(operation) {
        // Go reads the request after the banner and refuses an operation it does not know.
        if write_stdout(native_protocol_banner().as_bytes()) != ExitCode::SUCCESS {
            return ExitCode::FAILURE;
        }
        let mut input = Vec::new();
        let _ = std::io::stdin().lock().take(REQUEST_LIMIT as u64 + 1).read_to_end(&mut input);
        return reply_line(&request::Reply::refusal(operation, &input));
    }
    // On Windows the app can hand over a cancellation event for queries, plans and exports, opened before the banner.
    let export = operation == "native-export-csv" || operation == "native-export-jsonl";
    if (operation == "query" || operation == "explain" || export) && cancel_event::negotiate().is_err() {
        return ExitCode::FAILURE;
    }
    // The app reads the banner before it writes the request.
    let banner = native_protocol_banner();
    if write_stdout(banner.as_bytes()) != ExitCode::SUCCESS {
        return ExitCode::FAILURE;
    }
    if cancel_event::negotiated() && write_stdout(cancel_event::ACKNOWLEDGEMENT.as_bytes()) != ExitCode::SUCCESS {
        return ExitCode::FAILURE;
    }
    let limit = match operation {
        "native-import-inspect" | "native-import-preview" | "native-import-apply" => import::REQUEST_LIMIT,
        "native-data-transfer" => transfer::REQUEST_LIMIT,
        _ => REQUEST_LIMIT,
    };
    let input = match cancel_event::read_input(limit) {
        Some(Ok(input)) => input,
        Some(Err(_)) => Vec::new(),
        // A cancelled export ends with its status; any other request replies that it was cancelled.
        None if export => return ExitCode::FAILURE,
        None => return reply_line(&request::Reply::read_issue(issue::Issue::Cancelled)),
    };
    if input.len() > limit {
        return refuse(operation, &input, export);
    }
    let parsed = Request::parse(operation, &input);
    // An export under the event reads only SQL Server (`errSQLServerRequest`): it fails with its status.
    if cancel_event::negotiated() && export && parsed.as_ref().is_some_and(|request| !request.valid_sqlserver_source()) {
        return ExitCode::FAILURE;
    }
    if cancel_event::negotiated() && !export {
        if cancel_event::is_cancelled() {
            return reply_line(&request::Reply::read_issue(issue::Issue::Cancelled));
        }
        // The event is only for SQL Server's read-only queries: never run another query with it.
        if !parsed.as_ref().is_some_and(|request| request.sqlserver_read_only()) {
            return reply_line(&request::Reply::invalid());
        }
    }
    match parsed {
        Some(request) => answer(&request),
        None => refuse(operation, &input, export),
    }
}

/// A request this driver does not answer: an export fails with its status, any other request gets Go's refusal.
/// Requests the app sends are all answered; the refusals cover malformed and older shapes.
fn refuse(operation: &str, input: &[u8], export: bool) -> ExitCode {
    if export { ExitCode::FAILURE } else { reply_line(&request::Reply::refusal(operation, input)) }
}

/// `nativeOperationName`: a restore flag, or a lowercase name of letters, digits and hyphens.
fn native_operation_name(operation: &str) -> bool {
    if operation == recovery::RESTORE || operation == recovery::MYSQL_RESTORE {
        return true;
    }
    let bytes = operation.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_lowercase) && bytes[1..].iter().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

fn reply_line(reply: &request::Reply) -> ExitCode {
    let Ok(mut line) = json::go_encode(reply) else { return ExitCode::FAILURE };
    line.push('\n');
    write_stdout(line.as_bytes())
}

/// A SQL Server edit after the banner.
fn sqlserver_edit(operation: &str) -> ExitCode {
    if write_stdout(native_protocol_banner().as_bytes()) != ExitCode::SUCCESS {
        return ExitCode::FAILURE;
    }
    let mut input = Vec::new();
    if std::io::stdin().lock().take(sqlserver_edit::REQUEST_LIMIT as u64 + 1).read_to_end(&mut input).is_err() {
        input.clear();
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return ExitCode::FAILURE };
    let reply = runtime.block_on(sqlserver_edit::answer(operation, &input));
    let Ok(mut line) = json::go_encode(&reply) else { return ExitCode::FAILURE };
    line.push('\n');
    write_stdout(line.as_bytes())
}

/// An SSH master operation after the banner.
fn ssh_master_command(operation: &str) -> ExitCode {
    if write_stdout(native_protocol_banner().as_bytes()) != ExitCode::SUCCESS {
        return ExitCode::FAILURE;
    }
    let mut input = Vec::new();
    if std::io::stdin().lock().take(ssh_master::REQUEST_LIMIT as u64 + 1).read_to_end(&mut input).is_err() || input.len() > ssh_master::REQUEST_LIMIT {
        input.clear();
    }
    let reply = ssh_master::answer(operation, &input);
    let Ok(mut line) = json::go_encode(&reply) else { return ExitCode::FAILURE };
    line.push('\n');
    write_stdout(line.as_bytes())
}

/// `--capabilities`: the component name and protocol version, for the app's driver check. Anything else that starts
/// with the flag is refused, as the Go driver does.
fn capabilities(args: &[OsString]) -> ExitCode {
    if args.len() != 1 || args[0] != CAPABILITIES_ARGUMENT {
        return ExitCode::FAILURE;
    }
    write_stdout(capabilities_reply().as_bytes())
}

/// Answer a request after the banner.
fn answer(request: &Request) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(_) => return ExitCode::FAILURE,
    };
    // An export writes frames instead of a reply line; a failure is only its exit status.
    if let Some(format) = request.export_format() {
        return match runtime.block_on(request.export(format)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(export::Exit::TimeZone) => ExitCode::from(24),
            Err(export::Exit::Failure) => ExitCode::FAILURE,
        };
    }
    let mut reply = runtime.block_on(request::run(request));
    // `execute`'s error becomes the event's cancellation once it fired.
    if cancel_event::is_cancelled() {
        reply = request::Reply::read_issue(issue::Issue::Cancelled);
    }
    reply_line(&reply)
}

fn write_stdout(bytes: &[u8]) -> ExitCode {
    let mut stdout = std::io::stdout().lock();
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
