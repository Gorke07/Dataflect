//! The Redis console: one command line, split as redis-cli splits it, run only when it is on the read-only allowlist
//! and the server itself flags it read-only.
//!
//! Two independent checks guard every console command:
//!
//! 1. The allowlist below, fixed in the driver: commands that only read keys or the keyspace, chosen one by one.
//! 2. `COMMAND INFO` at run time ([`server_allows`]): the server's own flags must say `readonly`, must not say
//!    `write`, `admin`, `blocking`, `pubsub`, `noscript` or `may_replicate`, and every key specification must be
//!    read-only (`RO`, never `RW`, `OW`, `RM`, `insert`, `update` or `delete`). A command a server build changed, or a
//!    module command whose module is missing, is refused rather than trusted from the list alone.
//!
//! Left out on purpose, though Redis serves them to readers: `INFO`, `PING` and `TIME` (the server does not flag
//! them read-only, so the second check would refuse them anyway); `PFCOUNT` (flagged read-only, but its key
//! specification is `RW`: it may rewrite the HyperLogLog's cache and replicate that); `TOUCH` (flagged read-only, but
//! it changes the key's access time, which eviction reads); `XREAD` (can block); `KEYS` (walks the whole keyspace in
//! one call; `SCAN` pages); `SELECT` (the database comes from the profile or the object); `SORT_RO`, `LCS`, the set
//! algebra and random sampling (flagged read-only, but unbounded or not needed to read a key); and every scripting,
//! transaction, administration, pub/sub and write command.

use crate::redis_resp::Frame;

/// The most arguments one command line may have, the command name included.
pub(crate) const MAX_ARGUMENTS: usize = 1024;

/// The allowlisted commands, each with the subcommand it requires, if any. Names are upper case.
const ALLOWED: &[(&str, Option<&str>)] = &[
    // Strings.
    ("GET", None),
    ("MGET", None),
    ("STRLEN", None),
    ("GETRANGE", None),
    // Hashes.
    ("HGET", None),
    ("HMGET", None),
    ("HGETALL", None),
    ("HLEN", None),
    ("HKEYS", None),
    ("HVALS", None),
    ("HSCAN", None),
    ("HEXISTS", None),
    ("HSTRLEN", None),
    // Lists.
    ("LRANGE", None),
    ("LLEN", None),
    ("LINDEX", None),
    ("LPOS", None),
    // Sets.
    ("SMEMBERS", None),
    ("SCARD", None),
    ("SISMEMBER", None),
    ("SMISMEMBER", None),
    ("SSCAN", None),
    // Sorted sets. ZRANGESTORE, which writes, is a command of its own and not listed.
    ("ZRANGE", None),
    ("ZRANGEBYSCORE", None),
    ("ZRANGEBYLEX", None),
    ("ZREVRANGE", None),
    ("ZREVRANGEBYSCORE", None),
    ("ZSCORE", None),
    ("ZMSCORE", None),
    ("ZCARD", None),
    ("ZCOUNT", None),
    ("ZLEXCOUNT", None),
    ("ZRANK", None),
    ("ZREVRANK", None),
    ("ZSCAN", None),
    // Streams.
    ("XRANGE", None),
    ("XREVRANGE", None),
    ("XLEN", None),
    ("XINFO", Some("STREAM")),
    // Keys and the keyspace.
    ("TYPE", None),
    ("TTL", None),
    ("PTTL", None),
    ("EXPIRETIME", None),
    ("PEXPIRETIME", None),
    ("EXISTS", None),
    ("SCAN", None),
    ("DBSIZE", None),
    ("OBJECT", Some("ENCODING")),
    ("MEMORY", Some("USAGE")),
    // RedisJSON, when the module is loaded (Redis 8 bundles it); otherwise the server does not know them.
    ("JSON.GET", None),
    ("JSON.MGET", None),
    ("JSON.TYPE", None),
];

/// The command names the console accepts, with their required subcommands. The app's completion lists the same names
/// (`workbench_database_postgres_driver_redis.rs`); a test there and here pins both lists.
#[cfg(test)]
pub(crate) fn allowed_names() -> impl Iterator<Item = String> {
    ALLOWED.iter().map(|(name, sub)| match sub {
        Some(sub) => format!("{name} {sub}"),
        None => (*name).to_owned(),
    })
}

/// Why a command line is not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The text is not one well-formed command line.
    Syntax,
    /// The command is not on the allowlist.
    NotAllowed,
}

/// The arguments of one command line, split as redis-cli's `sdssplitargs` splits them: whitespace separates
/// arguments; in double quotes `\n \r \t \b \a \\ \" \xHH` are escapes and any other escaped character stands for
/// itself; in single quotes only `\'` is an escape; a closing quote must be followed by whitespace or the end; a
/// quote may start inside an unquoted argument (`a"b c"` is `ab c`). Unlike redis-cli, a line break outside quotes is
/// refused, so the input is exactly one command, and nothing is ever sent inline.
pub(crate) fn split(line: &str) -> Result<Vec<Vec<u8>>, Refusal> {
    let bytes = line.trim_matches(is_space_char).as_bytes();
    let mut arguments = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        while at < bytes.len() && is_space(bytes[at]) {
            if matches!(bytes[at], b'\n' | b'\r') {
                return Err(Refusal::Syntax);
            }
            at += 1;
        }
        if at == bytes.len() {
            break;
        }
        let mut current = Vec::new();
        let mut double = false;
        let mut single = false;
        loop {
            let Some(&byte) = bytes.get(at) else {
                if double || single {
                    return Err(Refusal::Syntax);
                }
                break;
            };
            if double {
                match byte {
                    b'\\' if bytes.get(at + 1) == Some(&b'x') && hex(bytes.get(at + 2)).is_some() && hex(bytes.get(at + 3)).is_some() => {
                        current.push((hex(bytes.get(at + 2)).unwrap_or_default() << 4) | hex(bytes.get(at + 3)).unwrap_or_default());
                        at += 4;
                        continue;
                    }
                    b'\\' if at + 1 < bytes.len() => {
                        current.push(match bytes[at + 1] {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            b'b' => 0x08,
                            b'a' => 0x07,
                            other => other,
                        });
                        at += 2;
                        continue;
                    }
                    b'"' => {
                        // The closing quote must end the argument.
                        if bytes.get(at + 1).is_some_and(|next| !is_space(*next)) {
                            return Err(Refusal::Syntax);
                        }
                        at += 1;
                        break;
                    }
                    other => current.push(other),
                }
            } else if single {
                match byte {
                    b'\\' if bytes.get(at + 1) == Some(&b'\'') => {
                        current.push(b'\'');
                        at += 2;
                        continue;
                    }
                    b'\'' => {
                        if bytes.get(at + 1).is_some_and(|next| !is_space(*next)) {
                            return Err(Refusal::Syntax);
                        }
                        at += 1;
                        break;
                    }
                    other => current.push(other),
                }
            } else {
                match byte {
                    byte if is_space(byte) => break,
                    b'"' => double = true,
                    b'\'' => single = true,
                    other => current.push(other),
                }
            }
            at += 1;
        }
        arguments.push(current);
        if arguments.len() > MAX_ARGUMENTS {
            return Err(Refusal::Syntax);
        }
    }
    if arguments.is_empty() {
        return Err(Refusal::Syntax);
    }
    Ok(arguments)
}

/// C's `isspace` in the C locale, as redis-cli uses.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn is_space_char(char: char) -> bool {
    char.is_ascii() && is_space(char as u8)
}

fn hex(byte: Option<&u8>) -> Option<u8> {
    char::from(*byte?).to_digit(16).map(|digit| digit as u8)
}

/// The `COMMAND INFO` name of an allowlisted command line (`get`, `object|encoding`), or why it is refused.
pub(crate) fn allowed(arguments: &[Vec<u8>]) -> Result<String, Refusal> {
    let name = arguments.first().ok_or(Refusal::Syntax)?;
    let name = std::str::from_utf8(name).map_err(|_| Refusal::NotAllowed)?.to_ascii_uppercase();
    let (_, sub) = ALLOWED.iter().find(|(allowed, _)| *allowed == name).ok_or(Refusal::NotAllowed)?;
    match sub {
        None => Ok(name.to_ascii_lowercase()),
        Some(sub) => {
            let given = arguments.get(1).and_then(|given| std::str::from_utf8(given).ok()).map(str::to_ascii_uppercase);
            if given.as_deref() == Some(*sub) { Ok(format!("{}|{}", name.to_ascii_lowercase(), sub.to_ascii_lowercase())) } else { Err(Refusal::NotAllowed) }
        }
    }
}

/// Flags that make a command unfit for the console, whatever else it is flagged.
const FORBIDDEN_FLAGS: [&str; 6] = ["write", "admin", "blocking", "pubsub", "noscript", "may_replicate"];
/// Key-specification flags that mean the command changes or removes a key.
const FORBIDDEN_KEY_FLAGS: [&str; 6] = ["RW", "OW", "RM", "insert", "update", "delete"];

/// Whether the server's `COMMAND INFO <name>` reply flags `name` read-only, as the module description says. Any
/// reply in another shape, or for another command, is a refusal.
pub(crate) fn server_allows(name: &str, reply: &Frame) -> bool {
    let Some([Frame::Array(info)]) = reply.items() else { return false };
    let text = |frame: &Frame| frame.text().map(str::to_owned);
    if info.len() < 7 || info.first().and_then(text).as_deref() != Some(name) {
        return false;
    }
    let Some(flags) = info[2].items().and_then(|items| items.iter().map(text).collect::<Option<Vec<_>>>()) else { return false };
    if !flags.iter().any(|flag| flag == "readonly") || flags.iter().any(|flag| FORBIDDEN_FLAGS.contains(&flag.as_str())) {
        return false;
    }
    // Key specifications came with Redis 7; every accepted server sends them (possibly none, for commands without
    // keys). Each one must be read-only.
    let Some(specs) = info.get(8).and_then(Frame::items) else { return false };
    specs.iter().all(|spec| {
        let Some(pairs) = spec.pairs() else { return false };
        let Some((_, flags)) = pairs.iter().find(|(key, _)| key.text() == Some("flags")) else { return false };
        let Some(flags) = flags.items().and_then(|items| items.iter().map(text).collect::<Option<Vec<_>>>()) else { return false };
        flags.iter().any(|flag| flag == "RO") && !flags.iter().any(|flag| FORBIDDEN_KEY_FLAGS.contains(&flag.as_str()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        split(line).unwrap().into_iter().map(|argument| String::from_utf8(argument).unwrap()).collect()
    }

    #[test]
    fn lines_split_as_redis_cli_splits_them() {
        assert_eq!(words("GET key"), ["GET", "key"]);
        assert_eq!(words("  hget   user:1\tname  "), ["hget", "user:1", "name"]);
        assert_eq!(words(r#"GET "a b""#), ["GET", "a b"]);
        assert_eq!(words(r#"GET "tab\there\n""#), ["GET", "tab\there\n"]);
        assert_eq!(words(r#"GET "q\"uote\\""#), ["GET", "q\"uote\\"]);
        assert_eq!(words(r#"GET "\x41\x62\q""#), ["GET", "Abq"]);
        assert_eq!(words(r#"GET 'it\'s' 'back\slash'"#), ["GET", "it's", "back\\slash"]);
        assert_eq!(words(r#"GET a"b c""#), ["GET", "ab c"]);
        assert_eq!(words(r#"GET """#), ["GET", ""]);
        assert_eq!(words("GET ''"), ["GET", ""]);
        assert_eq!(words("GET şema:ürün"), ["GET", "şema:ürün"]);
        // A line break is an argument's byte only inside quotes.
        assert_eq!(words("GET \"a\nb\""), ["GET", "a\nb"]);
        assert_eq!(words("GET key\n"), ["GET", "key"]);
        assert_eq!(split(r#"GET "\xff\x00""#).unwrap(), [b"GET".to_vec(), vec![0xff, 0]]);
    }

    #[test]
    fn malformed_lines_are_refused() {
        for line in ["", "   ", "\n", r#"GET "open"#, "GET 'open", r#"GET "a"b"#, "GET 'a'b", "GET a\nSET a b", "GET a\r\nFLUSHALL", "GET a \n FLUSHALL"] {
            assert_eq!(split(line), Err(Refusal::Syntax), "{line:?}");
        }
        let many = format!("MGET{}", " k".repeat(MAX_ARGUMENTS));
        assert_eq!(split(&many), Err(Refusal::Syntax));
        let most = format!("MGET{}", " k".repeat(MAX_ARGUMENTS - 1));
        assert_eq!(split(&most).unwrap().len(), MAX_ARGUMENTS);
    }

    fn decide(line: &str) -> Result<String, Refusal> {
        allowed(&split(line)?)
    }

    #[test]
    fn only_allowlisted_reads_pass() {
        for (line, name) in [
            ("get k", "get"),
            ("GET k", "get"),
            ("ZRANGE z 0 -1 WITHSCORES", "zrange"),
            ("object encoding k", "object|encoding"),
            ("MEMORY USAGE k", "memory|usage"),
            ("xinfo STREAM s", "xinfo|stream"),
            ("json.get doc $", "json.get"),
            ("SCAN 0 MATCH user:* COUNT 10", "scan"),
            ("DBSIZE", "dbsize"),
        ] {
            assert_eq!(decide(line).as_deref(), Ok(name), "{line}");
        }
        for line in [
            "SET k v",
            "DEL k",
            "FLUSHALL",
            "FLUSHDB",
            "MULTI",
            "EXEC",
            "EVAL \"return 1\" 0",
            "EVAL_RO \"return 1\" 0",
            "EVALSHA abc 0",
            "FCALL_RO f 0",
            "FUNCTION LIST",
            "SCRIPT EXISTS a",
            "MODULE LIST",
            "CONFIG GET databases",
            "CONFIG SET maxmemory 1",
            "DEBUG SLEEP 1",
            "MONITOR",
            "SUBSCRIBE c",
            "PSUBSCRIBE c",
            "SELECT 1",
            "CLIENT LIST",
            "KEYS *",
            "SHUTDOWN",
            "INFO",
            "PING",
            "PFCOUNT h",
            "TOUCH k",
            "XREAD STREAMS s 0",
            "ZRANGESTORE d z 0 -1",
            "OBJECT FREQ k",
            "OBJECT",
            "MEMORY DOCTOR",
            "XINFO GROUPS s",
            "JSON.SET doc $ 1",
            "SORT_RO l",
            "GETDEL k",
            "GETEX k",
            "HGETDEL h FIELDS 1 f",
        ] {
            assert_eq!(decide(line), Err(Refusal::NotAllowed), "{line}");
        }
        // A write smuggled through quoting stays one argument of an allowed read, or is not a command at all.
        assert_eq!(split(r#"GET "k\r\nSET k v""#).unwrap().len(), 2);
        assert_eq!(decide(r#""SET" k v"#), Err(Refusal::NotAllowed));
        assert_eq!(decide(r#""GET k""#), Err(Refusal::NotAllowed));
        assert_eq!(decide("\"\\x47ET\" k").as_deref(), Ok("get"));
        assert_eq!(decide("\"\\xff\" k"), Err(Refusal::NotAllowed));
        assert!(allowed_names().any(|name| name == "XINFO STREAM"));
    }

    fn simple(text: &str) -> Frame {
        Frame::Simple(text.as_bytes().to_vec())
    }

    fn spec(flags: &[&str]) -> Frame {
        Frame::Map(vec![(simple("flags"), Frame::Set(flags.iter().map(|flag| simple(flag)).collect()))])
    }

    /// A `COMMAND INFO` reply as Redis 8 sends it in RESP3.
    fn info(name: &str, flags: &[&str], specs: Vec<Frame>) -> Frame {
        Frame::Array(vec![Frame::Array(vec![
            Frame::Bulk(name.as_bytes().to_vec()),
            Frame::Integer(2),
            Frame::Set(flags.iter().map(|flag| simple(flag)).collect()),
            Frame::Integer(1),
            Frame::Integer(1),
            Frame::Integer(1),
            Frame::Set(vec![simple("@read")]),
            Frame::Set(Vec::new()),
            Frame::Array(specs),
            Frame::Set(Vec::new()),
        ])])
    }

    #[test]
    fn the_server_must_flag_the_command_read_only() {
        assert!(server_allows("get", &info("get", &["readonly", "fast"], vec![spec(&["RO", "access"])])));
        assert!(server_allows("dbsize", &info("dbsize", &["readonly", "fast"], Vec::new())));
        assert!(server_allows("json.get", &info("json.get", &["readonly", "module"], vec![spec(&["RO"])])));
        // INFO as Redis 8 flags it: not read-only.
        assert!(!server_allows("info", &info("info", &["loading", "stale"], Vec::new())));
        // PFCOUNT: read-only, but its key specification may rewrite the key.
        assert!(!server_allows("pfcount", &info("pfcount", &["readonly"], vec![spec(&["RW", "access"])])));
        for flag in FORBIDDEN_FLAGS {
            assert!(!server_allows("get", &info("get", &["readonly", flag], vec![spec(&["RO"])])), "{flag}");
        }
        for flag in FORBIDDEN_KEY_FLAGS {
            assert!(!server_allows("get", &info("get", &["readonly"], vec![spec(&["RO", flag])])), "{flag}");
        }
        // A key specification without RO, or without flags at all.
        assert!(!server_allows("get", &info("get", &["readonly"], vec![spec(&["access"])])));
        assert!(!server_allows("get", &info("get", &["readonly"], vec![Frame::Map(Vec::new())])));
        // Unknown to the server, another command's reply, or another shape.
        assert!(!server_allows("get", &Frame::Array(vec![Frame::Null])));
        assert!(!server_allows("get", &info("set", &["readonly"], Vec::new())));
        assert!(!server_allows("get", &Frame::Error(b"NOPERM".to_vec())));
        assert!(!server_allows("get", &Frame::Array(Vec::new())));
        let Frame::Array(mut outer) = info("get", &["readonly"], Vec::new()) else { unreachable!() };
        let Frame::Array(inner) = &mut outer[0] else { unreachable!() };
        inner.truncate(8);
        assert!(!server_allows("get", &Frame::Array(outer)));
    }
}
