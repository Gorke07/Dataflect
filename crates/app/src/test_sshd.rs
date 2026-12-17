//! Skips for tests that need an external tool. (Codeyard's throwaway `sshd` fixture stayed behind with its remote agent.)

/// Call right before an early `return` in a test that needs an external tool. Prints a visible SKIPPED line;
/// `DATAFLECT_REQUIRE_TOOLS=1` (or a list such as `psql,mysql`) turns the skip into a failure.
pub fn skip_missing(tools: &str) {
    skip_tool(tools, "which is unavailable");
}

fn skip_tool(tools: &str, state: &str) {
    let test = std::thread::current().name().unwrap_or("?").to_string();
    if let Some(req) = std::env::var("DATAFLECT_REQUIRE_TOOLS").ok().filter(|r| !r.is_empty()) {
        let wanted = req == "1" || tools.split(',').any(|t| req.split(',').any(|r| r == t));
        assert!(!wanted, "{test}: needs {tools}, {state}, and DATAFLECT_REQUIRE_TOOLS={req}");
    }
    eprintln!("SKIPPED {test}: needs {tools}, {state} (set DATAFLECT_REQUIRE_TOOLS=1 to make this an error)");
}
