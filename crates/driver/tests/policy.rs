//! The managed database write policy: the Rust driver reads policy files as the Go build does.

mod common;

use std::io::Write;
use std::process::{Command, Stdio};

/// Run the policy diagnostic: its output and exit code.
fn diagnose(driver: &std::path::Path, args: &[&str], stdin: &[u8], env: &[(&str, &std::ffi::OsStr)]) -> (String, Option<i32>) {
    let mut command = Command::new(driver);
    command.args(args).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    command.envs(env.iter().copied());
    let mut child = command.spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin);
    let output = child.wait_with_output().unwrap();
    (String::from_utf8_lossy(&output.stdout).into_owned(), output.status.code())
}

fn same(args: &[&str], stdin: &[u8], env: &[(&str, &std::ffi::OsStr)]) -> Option<String> {
    let (recorded, _) = common::reference_with(|go| {
        let (stdout, code) = diagnose(go, args, stdin, env);
        (common::Outcome { raw: stdout.as_bytes().to_vec(), stdout, code }, std::time::Duration::ZERO)
    });
    let want = (recorded.stdout, recorded.code);
    let have = diagnose(&common::rust_driver(), args, stdin, env);
    assert_eq!(have, want, "{args:?} {}", String::from_utf8_lossy(stdin));
    Some(want.0)
}

const POLICIES: &[&str] = &[
    r#"{"version":1,"allowed_write_environments":["development"]}"#,
    r#"{"version":1,"allowed_write_environments":[]}"#,
    r#"{"version":1,"allowed_write_environments":["development","development"]}"#,
    r#"{"version":1,"allowed_write_environments":["production"]}"#,
    r#"{"version":1,"allowed_write_environments":null}"#,
    r#"{"version":1}"#,
    r#"{"version":3,"allowed_write_environments":[]}"#,
    r#"{"version":1,"allowed_write_environments":[],"endpoints":[]}"#,
    r#"{"version":2,"allowed_write_environments":[]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":null}"#,
    r#"{"version":1.0,"allowed_write_environments":[]}"#,
    r#"{"version":1,"version":1,"allowed_write_environments":[]}"#,
    r#"{"version":1,"allowed_write_environments":[]} {}"#,
    r#"{"version":1,"allowed_write_environments":[],"other":1}"#,
    r#"{"version":1,"allowed_write_environments":["\ud800"]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"postgres","host":"DB.Example.com.","port":5432,"database":"app","environment":"staging"}]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"postgres","host":"::ffff:10.0.0.1","port":5432,"database":"app","environment":"production","ssh_bastion":"jump"}]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"postgres","host":"db","port":5432,"database":"app","environment":"staging"},{"engine":"postgres","host":"DB","port":5432,"database":"app","environment":"production"}]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"postgres","host":"db","port":0,"database":"app","environment":"staging"}]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"sqlserver","host":"db","port":1,"database":"app","environment":"staging","ssh_bastion":"jump"}]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"postgres","host":"db","port":1,"database":"a\u200bb","environment":"staging"}]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"postgres","host":"db","port":1,"database":"app","environment":"staging","engine":"mysql"}]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"postgres","host":"db","port":1,"database":"app","environment":"qa"}]}"#,
    r#"{"Version":1,"allowed_write_environments":[]}"#,
    r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"Engine":"postgres","host":"db","port":1,"database":"app","environment":"staging"}]}"#,
    r#"{"version":1,"allowed_write_environments":["\udc00"]}"#,
    r#"{"version":1e0,"allowed_write_environments":[]}"#,
    r#"[]"#,
    "",
];

#[test]
fn policies_validate_as_in_go() {
    let _replies = common::replies();
    for policy in POLICIES {
        if same(&["--check-database-write-policy", "--validate-stdin"], policy.as_bytes(), &[]).is_none() {
            return;
        }
    }
    same(&["--check-database-write-policy", "--validate-stdin"], &vec![b' '; 16 * 1024 + 1], &[]);
    for args in
        [&["--check-database-write-policy", "--other"][..], &["--check-database-write-policyx"], &["--check-database-write-policy", "--validate-stdin", "x"]]
    {
        same(args, b"", &[]);
    }
}

#[test]
fn supplemental_policies_load_as_in_go() {
    let _replies = common::replies();
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    assert_eq!(
        same(&["--check-database-write-policy"], b"", &[]).as_deref().unwrap_or("{\"version\":1,\"status\":\"not_configured\"}\n"),
        "{\"version\":1,\"status\":\"not_configured\"}\n"
    );
    for (index, policy) in POLICIES.iter().enumerate() {
        let file = path(&format!("policy{index}.json"));
        std::fs::write(&file, policy).unwrap();
        same(&["--check-database-write-policy"], b"", &[("DATAFLECT_DATABASE_POLICY", file.as_os_str())]);
    }
    std::fs::write(path("valid.json"), POLICIES[0]).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(path("valid.json"), path("link.json")).unwrap();
    std::fs::create_dir(path("dir.json")).unwrap();
    std::fs::write(path("large.json"), vec![b' '; 16 * 1024 + 1]).unwrap();
    for file in [path("link.json"), path("dir.json"), path("missing.json"), path("large.json"), "relative.json".into(), "".into()] {
        same(&["--check-database-write-policy"], b"", &[("DATAFLECT_DATABASE_POLICY", file.as_os_str())]);
    }
}
