//! Read a pasted connection URL (`postgres://user:secret@host:5432/db`) into the connection form's fields.

use super::Engine;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ConnectionUrl {
    pub(super) engine: Engine,
    pub(super) host: String,
    pub(super) port: Option<u16>,
    pub(super) database: Option<String>,
    pub(super) user: Option<String>,
    pub(super) password: Option<String>,
}

/// Parse a single-host connection URL. Query parameters (`sslmode=…`) are ignored: TLS and other options have their
/// own controls, and guessing them from a URL could silently weaken the connection. Anything else returns `None`, so
/// ordinary host names are left alone.
pub(super) fn parse(text: &str) -> Option<ConnectionUrl> {
    let (scheme, rest) = text.trim().split_once("://")?;
    let engine = match scheme.to_ascii_lowercase().as_str() {
        // CockroachDB also accepts `postgresql://` URLs, but such a URL names no engine: it stays PostgreSQL, and a
        // CockroachDB server reached through it is refused with a hint to choose CockroachDB.
        "postgres" | "postgresql" => Engine::Postgres,
        "cockroachdb" | "cockroach" => Engine::Cockroach,
        "mysql" | "mariadb" => Engine::Mysql,
        "sqlserver" | "mssql" => Engine::SqlServer,
        // Dataflect reads ClickHouse only over its HTTPS interface, whichever of the two schemes names it; a URL's port
        // for the native or plain HTTP interface fails the TLS handshake instead of downgrading.
        "clickhouse" | "clickhouses" => Engine::ClickHouse,
        // Dataflect reads Redis only with verified TLS, as every other server engine: `redis://` does not downgrade to
        // plain TCP, and a server listening without TLS on the URL's port fails the handshake instead.
        "redis" | "rediss" => Engine::Redis,
        _ => return None,
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (userinfo, address) = match authority.rsplit_once('@') {
        Some((userinfo, address)) => (Some(userinfo), address),
        None => (None, authority),
    };
    let (host, port) = if let Some(bracketed) = address.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']')?;
        (host, if after.is_empty() { None } else { Some(after.strip_prefix(':')?) })
    } else {
        match address.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (address, None),
        }
    };
    if host.is_empty() || host.contains(',') {
        return None;
    }
    let port = match port {
        Some(port) => Some(port.parse::<u16>().ok().filter(|port| *port > 0)?),
        None => None,
    };
    let (user, password) = match userinfo {
        Some(userinfo) => match userinfo.split_once(':') {
            Some((user, password)) => (Some(decode(user)?), Some(decode(password)?)),
            None => (Some(decode(userinfo)?), None),
        },
        None => (None, None),
    };
    let database = Some(decode(path)?).filter(|database| !database.is_empty());
    // `user:@host` names no password, so a password entered earlier is kept.
    let password = password.filter(|password| !password.is_empty());
    Some(ConnectionUrl { engine, host: decode(host)?, port, database, user: user.filter(|user| !user.is_empty()), password })
}

/// Percent-decode one URL component; invalid escapes or bytes that are not UTF-8 reject the whole URL.
fn decode(component: &str) -> Option<String> {
    let bytes = component.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = component.get(index + 1..index + 3)?;
            output.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(output).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_part_of_a_postgres_url() {
        let url = parse(" postgresql://app%40corp:p%3Ass@db.example.com:6543/sales%20eu?sslmode=require ").unwrap();
        assert_eq!(
            url,
            ConnectionUrl {
                engine: Engine::Postgres,
                host: "db.example.com".into(),
                port: Some(6543),
                database: Some("sales eu".into()),
                user: Some("app@corp".into()),
                password: Some("p:ss".into()),
            }
        );
    }

    #[test]
    fn accepts_other_engines_ipv6_and_missing_parts() {
        let url = parse("mysql://[::1]/shop").unwrap();
        assert_eq!(
            (url.engine, url.host.as_str(), url.port, url.database.as_deref(), url.user, url.password),
            (Engine::Mysql, "::1", None, Some("shop"), None, None)
        );
        let url = parse("sqlserver://sa@sql.local:1444").unwrap();
        assert_eq!((url.engine, url.port, url.database, url.user.as_deref()), (Engine::SqlServer, Some(1444), None, Some("sa")));
        assert_eq!(parse("mariadb://[fe80::1]:3307").unwrap().port, Some(3307));
        let url = parse("cockroachdb://reader:s%40cret@crdb.example:26257/defaultdb?sslmode=verify-full").unwrap();
        assert_eq!(
            url,
            ConnectionUrl {
                engine: Engine::Cockroach,
                host: "crdb.example".into(),
                port: Some(26257),
                database: Some("defaultdb".into()),
                user: Some("reader".into()),
                password: Some("s@cret".into()),
            }
        );
        assert_eq!(parse("COCKROACH://crdb.example/app").unwrap().engine, Engine::Cockroach);
        // A PostgreSQL URL names PostgreSQL even when its port is CockroachDB's.
        assert_eq!(parse("postgresql://crdb.example:26257/app").unwrap().engine, Engine::Postgres);
        let url = parse("clickhouses://reader:p%23ss@ch.example:8443/default?secure=true").unwrap();
        assert_eq!(
            url,
            ConnectionUrl {
                engine: Engine::ClickHouse,
                host: "ch.example".into(),
                port: Some(8443),
                database: Some("default".into()),
                user: Some("reader".into()),
                password: Some("p#ss".into()),
            }
        );
        let plain = parse("ClickHouse://ch.example/analytics").unwrap();
        assert_eq!((plain.engine, plain.port, plain.database.as_deref()), (Engine::ClickHouse, None, Some("analytics")));
        let url = parse("rediss://reader:p%40ss@cache.example:6380/3").unwrap();
        assert_eq!(
            url,
            ConnectionUrl {
                engine: Engine::Redis,
                host: "cache.example".into(),
                port: Some(6380),
                database: Some("3".into()),
                user: Some("reader".into()),
                password: Some("p@ss".into()),
            }
        );
        // redis-cli's `:password@` form names no user: the form keeps Redis's `default`. Both schemes mean TLS.
        let url = parse("redis://:secret@cache.example").unwrap();
        assert_eq!((url.engine, url.port, url.database, url.user, url.password.as_deref()), (Engine::Redis, None, None, None, Some("secret")));
    }

    #[gpui::test]
    fn a_url_pasted_into_host_fills_the_form_and_hides_the_password(cx: &mut gpui::TestAppContext) {
        use crate::workbench::{OpenDatabaseManager, Page};
        use gpui::Focusable;
        let _english = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| page.open_new_database_connection_form(window, cx));
        let host = page.read_with(cx, |page, _| page.postgres.connection_form.as_ref().expect("connection form").host.clone());
        // Typing a URL one character at a time is left alone: `postgres://u` must not become a host of `u`.
        page.update_in(cx, |_, window, cx| window.focus(&host.focus_handle(cx)));
        cx.simulate_input("postgres://u:p@h/d");
        cx.run_until_parked();
        assert_eq!(host.read_with(cx, |field, _| field.text().to_owned()), "postgres://u:p@h/d");
        assert!(page.read_with(cx, |page, _| page.postgres.connection_form.as_ref().unwrap().password.is_none()));
        host.update(cx, |field, cx| field.set_text("", cx));
        cx.run_until_parked();
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("mysql://report:s3cr%23t@db.internal:3307/sales".into()));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-v" } else { "ctrl-v" });
        cx.run_until_parked();
        page.read_with(cx, |page, cx| {
            let form = page.postgres.connection_form.as_ref().unwrap();
            let text = |field: &gpui::Entity<crate::input::TextField>| field.read(cx).text().to_owned();
            assert_eq!(form.engine, Engine::Mysql);
            assert_eq!([text(&form.host), text(&form.port), text(&form.database), text(&form.user)], ["db.internal", "3307", "sales", "report"]);
            assert_eq!(form.password.as_deref(), Some("s3cr#t"));
        });
        host.update(cx, |field, cx| field.set_text("db.other", cx));
        cx.run_until_parked();
        page.read_with(cx, |page, cx| {
            let form = page.postgres.connection_form.as_ref().unwrap();
            assert_eq!(form.host.read(cx).text(), "db.other", "a plain host is typed as is");
            assert_eq!(form.port.read(cx).text(), "3307");
        });
        host.update(cx, |field, cx| field.set_text("postgres://other:@db.next", cx));
        cx.run_until_parked();
        page.read_with(cx, |page, cx| {
            let form = page.postgres.connection_form.as_ref().unwrap();
            assert_eq!((form.engine, form.host.read(cx).text(), form.user.read(cx).text()), (Engine::Postgres, "db.next", "other"));
            assert_eq!(form.password.as_deref(), Some("s3cr#t"), "an empty password in the URL keeps the one entered");
        });
    }

    #[test]
    fn leaves_plain_hosts_and_malformed_urls_alone() {
        for text in [
            "localhost",
            "db.example.com:5432",
            "https://example.com",
            "postgres://",
            "postgres://host:99999/db",
            "postgres://host:0/db",
            "postgres://a,b/db",
            "postgres://user:%zz@host/db",
            "postgres://[::1/db",
            // A DuckDB file has no server URL: a pasted one must never turn the server form into a DuckDB form.
            "duckdb:///data/shop.duckdb",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
