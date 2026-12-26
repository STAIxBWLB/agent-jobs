//! `ajob manifest` and the stdio server, driven like an MCP client.
use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout},
    time::{Duration, Instant},
};

const REFERENCE: &str = "sample/vars#KEY";

fn hello(version: &str) -> Value {
    json!({
        "protocolVersion":version, "capabilities":{},
        "clientInfo":{"name":"test", "version":"1"}
    })
}

/// One client connection. Every reply is checked for private values.
pub(super) struct Session {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    private: Vec<String>,
}

impl Session {
    /// Start the server and finish the handshake.
    pub(super) fn open(f: &Fixture, command: &mut Command) -> Self {
        let mut session = Self::start(f, command);
        let hello = session.ask("initialize", hello("2025-11-25"));
        assert_eq!(hello["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(hello["result"]["serverInfo"]["name"], "ajob");
        session.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        session
    }

    fn start(f: &Fixture, command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let root = f.root();
        Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            private: vec![
                SECRET.into(),
                REFERENCE.into(),
                root.display().to_string(),
                root.canonicalize().unwrap().display().to_string(),
            ],
        }
    }

    fn send(&mut self, line: &str) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{line}").unwrap();
        input.flush().unwrap();
    }

    fn reply(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        for private in &self.private {
            assert!(!line.contains(private), "{private} in {line}");
        }
        serde_json::from_str(&line).unwrap()
    }

    /// Send a call without waiting, so that several can queue up.
    fn queue(&mut self, id: u64, tool: &str, arguments: Value) {
        let params = json!({"name":tool,"arguments":arguments});
        let call = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params});
        self.send(&call.to_string());
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc":"2.0","id":7,"method":method,"params":params}).to_string());
        let reply = self.reply();
        assert_eq!(reply["id"], 7);
        reply
    }

    pub(super) fn send_call(&mut self, tool: &str, arguments: Value) {
        self.queue(7, tool, arguments);
    }

    /// The data of a successful call.
    pub(super) fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.send_call(tool, arguments);
        self.data()
    }

    pub(super) fn data(&mut self) -> Value {
        let reply = self.reply();
        assert_eq!(reply["id"], 7);
        let result = &reply["result"];
        assert_eq!(result["isError"], false, "{reply}");
        let text = result["content"][0]["text"].as_str().unwrap();
        let data = &result["structuredContent"];
        assert_eq!(&serde_json::from_str::<Value>(text).unwrap(), data);
        data.clone()
    }

    /// The message of a call that failed in the workspace.
    pub(super) fn fail(&mut self, tool: &str, arguments: Value) -> String {
        let reply = self.ask("tools/call", json!({"name":tool,"arguments":arguments}));
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let text = &reply["result"]["content"][0]["text"];
        text.as_str().unwrap().to_owned()
    }

    /// Close stdin and expect a clean exit.
    pub(super) fn close(mut self) {
        drop(self.input.take());
        assert!(self.child.wait().unwrap().success());
    }
}

fn next_frame(id: &str, after: &str, count: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"ajob_next","arguments":{{"id":"explicit","after":{after},"count":{count}}}}}}}"#
    )
}

/// Two installed jobs. One has a private value, the other a secret reference.
fn private() -> Fixture {
    let f = standalone("/usr/bin/true");
    let first = f.read(JOBS);
    let second = first
        .split_once("[[jobs]]")
        .unwrap()
        .1
        .replace("\"explicit\"", "\"second\"")
        .replace(
            "command =",
            &format!("secretEnv = {{ KEY = \"{REFERENCE}\" }}, command ="),
        );
    let first = first.replace(
        "command =",
        &format!("env = {{ TOKEN = \"{SECRET}\" }}, command ="),
    );
    f.write(JOBS, &format!("{first}[[jobs]]{second}"));
    f.apply(&["install"]);
    f
}

/// Every file with its content.
fn tree(f: &Fixture) -> Vec<(String, Vec<u8>)> {
    walk(f.root(), f.root())
        .into_iter()
        .map(|name| {
            let bytes = fs::read(f.root().join(&name)).unwrap();
            (name, bytes)
        })
        .collect()
}

#[test]
fn the_manifest_needs_no_workspace_and_lists_the_served_tools() {
    let empty = tempfile::tempdir().unwrap();
    let manifest = |args: &[&str]| {
        let out = Command::new(AJOB)
            .args(args)
            .current_dir(&empty)
            .output()
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{args:?}");
        output(out)
    };
    let shown = manifest(&["manifest", "--json"]);
    assert_eq!(shown, manifest(&["manifest"]));
    assert_eq!(shown["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(shown["mcp"]["server"], "ajob");
    assert_eq!(shown["mcp"]["shared"], false);
    assert_eq!(
        shown["consolePlugin"],
        json!({"path":"console/plugin.ts", "api":1})
    );
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);

    let f = Fixture::new();
    let mut server = Session::open(&f, &mut f.command(&["mcp"]));
    let listed = server.ask("tools/list", json!({}));
    let served: Vec<_> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            json!({"name":tool["name"], "readOnly":tool["annotations"]["readOnlyHint"]})
        })
        .collect();
    assert_eq!(shown["mcp"]["tools"], json!(served));
    server.close();
}

#[test]
fn every_tool_reads_the_launch_directory_and_changes_nothing() {
    let f = private();
    let row = f.call(&["run", "explicit"]);
    let rows: Vec<_> = (0..25)
        .map(|n| {
            let mut row = row.clone();
            row["runId"] = json!(format!("run-{n}"));
            row
        })
        .collect();
    f.put(RECEIPTS, json!({"explicit":rows}));
    let before = tree(&f);
    let mut server = Session::open(
        &f,
        Command::new(AJOB)
            .arg("mcp")
            .current_dir(f.root())
            .env("HOME", f.root().join("home")),
    );

    let mut status = server.call("ajob_status", json!({}));
    assert_eq!(status["mode"], "simulated");
    assert_eq!(status["scheduler"], "launchd");
    for added in ["mode", "scheduler"] {
        status.as_object_mut().unwrap().remove(added);
    }
    assert_eq!(status, f.call(&["status", "--diagnose"]));

    let next = server.call(
        "ajob_next",
        json!({"id":"explicit","after":1_800_000_000,"count":2}),
    );
    let args = ["next", "explicit", "--after", "1800000000", "--count", "2"];
    assert_eq!(next["runs"], f.call(&args));
    assert_eq!(next["mode"], "simulated");
    let next = server.call("ajob_next", json!({"id":"explicit"}));
    assert_eq!(next["runs"].as_array().unwrap().len(), 5);
    // A client may write an integer as a decimal or with an exponent. These go
    // out as text, because `json!` would already round them.
    for (after, count) in [
        ("1.8e9", "2.0"),
        ("1800000000.0000000000", "2.0000000000000000000"),
        ("18000000000000000000E-10", "0.2e+1"),
    ] {
        server.send(&next_frame("7.0", after, count));
        let reply = server.reply();
        assert_eq!(reply["id"], 7, "{reply}");
        let next = &reply["result"]["structuredContent"];
        assert_eq!(next["after"], 1_800_000_000_u64, "{reply}");
        assert_eq!(next["runs"], f.call(&args));
    }
    // An ID gets the same reply however it is written.
    for (plain, other) in [
        ("10000000000000000000", "1e19"),
        ("18446744073709551615", "1844674407370955161.5e1"),
        ("9223372036854775808", "9223372036854775808.0"),
        ("-9223372036854775808", "-9223372036854775808.0"),
    ] {
        let [plain, other] = [plain, other].map(|id| {
            server.send(&next_frame(id, "1800000000", "2"));
            server.reply()
        });
        assert_eq!(plain["result"]["isError"], false, "{plain}");
        assert_eq!(plain, other);
    }
    server.send(&next_frame("7", "1000000001.0000000000", "1"));
    let next = server.reply();
    assert_eq!(
        next["result"]["structuredContent"]["after"], 1_000_000_001,
        "{next}"
    );

    let receipts = server.call("ajob_receipts", json!({"id":"explicit"}));
    assert_eq!(receipts["mode"], "simulated");
    let shown = receipts["receipts"].as_array().unwrap();
    assert_eq!(shown.len(), 20);
    assert_eq!(shown[0]["runId"], "run-24");
    assert_eq!(shown[19]["runId"], "run-5");
    // Everything in a receipt is shown except the two process identities.
    let mut expected = rows[24].clone();
    expected["steps"] = json!([]);
    for hidden in ["owner", "child"] {
        assert!(expected.as_object_mut().unwrap().remove(hidden).is_some());
    }
    assert_eq!(shown[0], expected);
    let receipts = server.call("ajob_receipts", json!({"id":"second"}));
    assert_eq!(receipts["receipts"], json!([]));

    for tool in ["ajob_next", "ajob_receipts"] {
        let message = server.fail(tool, json!({"id":SECRET}));
        assert!(message.starts_with("Unknown job."), "{message}");
    }
    let late = json!({"id":"explicit","after":8_210_266_790_399_u64,"count":100});
    let message = server.fail("ajob_next", late);
    assert!(message.starts_with("Too few occurrences"), "{message}");
    server.close();
    assert_eq!(tree(&f), before);
}

#[test]
fn an_unreadable_workspace_points_to_doctor() {
    let f = private();
    let mut server = Session::open(&f, &mut f.command(&["mcp"]));
    // An inventory is missing until the first live installation.
    for (file, broken) in [(SCHEDULER, None), (JOBS, Some(SECRET))] {
        let saved = f.read(file);
        match broken {
            Some(text) => f.write(file, text),
            None => fs::remove_file(f.root().join(file)).unwrap(),
        }
        for (tool, arguments) in [
            ("ajob_status", json!({})),
            ("ajob_next", json!({"id":"explicit"})),
            ("ajob_receipts", json!({"id":"explicit"})),
        ] {
            let message = server.fail(tool, arguments);
            assert!(
                message.contains("Run ajob --workspace . doctor"),
                "{message}"
            );
        }
        f.write(file, &saved);
        server.call("ajob_status", json!({}));
    }
    server.close();
}

#[test]
fn a_run_without_its_owner_reads_as_interrupted() {
    let f = private();
    let mut row = f.call(&["run", "explicit"]);
    row["processOutcome"] = json!("running");
    row["finishedAt"] = Value::Null;
    row["exitCode"] = Value::Null;
    row["ledgerRecorded"] = json!(false);
    f.put(RECEIPTS, json!({"explicit":[row]}));
    let before = tree(&f);
    let mut server = Session::open(&f, &mut f.command(&["mcp"]));
    let receipts = server.call("ajob_receipts", json!({"id":"explicit"}));
    assert_eq!(receipts["receipts"][0]["processOutcome"], "interrupted");
    assert!(receipts["receipts"][0]["finishedAt"].is_null());
    server.close();
    assert_eq!(tree(&f), before);
}

#[test]
fn a_held_workspace_is_busy_and_an_idle_server_holds_nothing() {
    let f = private();
    let mut server = Session::open(&f, &mut f.command(&["mcp"]));
    let holder = f.hold_workspace();
    // The calls queue up, and each gets its own 2 seconds. A slow machine can
    // only make a wait longer, but the first reply may be read late, which
    // shortens the wait measured for the second.
    let calls = [
        ("ajob_status", json!({})),
        ("ajob_next", json!({"id":"explicit"})),
        ("ajob_receipts", json!({"id":"explicit"})),
    ];
    let mut start = Instant::now();
    for (id, (tool, arguments)) in (1..).zip(&calls) {
        server.queue(id, tool, arguments.clone());
    }
    for id in 1..=calls.len() {
        let reply = server.reply();
        let waited = start.elapsed();
        start = Instant::now();
        assert_eq!(reply["id"], id);
        let message = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(message.starts_with("Workspace busy."), "{message}");
        let limit = Duration::from_secs(1)..Duration::from_secs(7);
        assert!(limit.contains(&waited), "reply {id} after {waited:?}");
    }
    assert_eq!(server.ask("ping", json!({}))["result"], json!({}));
    drop(holder);
    server.call("ajob_status", json!({}));
    // The reply has arrived, so the lock is free although the server runs on.
    fs::File::open(f.root()).unwrap().try_lock().unwrap();
    server.close();
}

#[test]
fn bad_input_gets_an_error_and_the_session_goes_on() {
    let f = private();
    let mut server = Session::start(&f, &mut f.command(&["mcp"]));
    let early = server.ask("tools/list", json!({}));
    assert_eq!(early["error"]["code"], -32600);
    drop(server);

    let mut server = Session::open(&f, &mut f.command(&["mcp"]));
    let deep = "[".repeat(200) + &"]".repeat(200);
    let long = format!("{{\"pad\":\"{}\"}}", "x".repeat(1024 * 1024));
    for (line, code) in [
        ("not json", -32700),
        ("", -32700),
        (long.as_str(), -32700),
        ("[]", -32600),
        (r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#, -32600),
        (r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#, -32600),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":[]}"#,
            -32602,
        ),
        (r#"{"jsonrpc":"2.0","id":1,"method":"jobs/run"}"#, -32601),
        (r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#, -32600),
        // The fields that make it a stateless request are missing.
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#,
            -32602,
        ),
        // As a float this is 1.
        (
            &next_frame("1.0000000000000000001", "1800000000", "2"),
            -32600,
        ),
        // One more than the largest ID, in both forms, and a fraction near it.
        (
            &next_frame("18446744073709551616", "1800000000", "2"),
            -32600,
        ),
        (
            &next_frame("1844674407370955161.6e1", "1800000000", "2"),
            -32600,
        ),
        (
            &next_frame("1000000000000000000.05e1", "1800000000", "2"),
            -32600,
        ),
        // serde_json would read these objects as 1, 1, 2 and valid parameters.
        (
            &next_frame(&hidden("$serde", "1"), "1800000000", "2"),
            -32700,
        ),
        (
            &next_frame(&hidden(r"\u0024serde", "1"), "1800000000", "2"),
            -32700,
        ),
        (
            &next_frame("1", "1800000000", &hidden("$serde", "2")),
            -32700,
        ),
        (
            &format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}}"#,
                hidden("$serde", r#"{\"name\":\"ajob_status\"}"#)
            ),
            -32700,
        ),
        (deep.as_str(), -32700),
        (&next_frame("1", "1", "1e99999999999999999999"), -32700),
    ] {
        server.send(line);
        let reply = server.reply();
        assert_eq!(reply["error"]["code"], code, "{reply}");
    }
    for params in [
        json!({}),
        json!({"name":"ajob_run","arguments":{"id":"explicit"}}),
        json!({"name":"ajob_status","arguments":[]}),
        json!({"name":"ajob_status","extra":1}),
    ] {
        let reply = server.ask("tools/call", params);
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
    let reply = server.ask("tools/list", json!({"cursor":"next"}));
    assert_eq!(reply["error"]["code"], -32602, "{reply}");
    // A notification never runs a tool or gets a reply.
    server.send(r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"ajob_status"}}"#);
    server.call("ajob_status", json!({}));
    server.close();
}

/// An object that serde_json parses to its content when it builds a `Value`.
fn hidden(start: &str, content: &str) -> String {
    format!(r#"{{ "{start}_json::private::RawValue":"{content}"}}"#)
}

#[test]
fn invalid_arguments_get_a_tool_result() {
    const INVALID: &str = "Invalid arguments.";
    let f = private();
    let mut server = Session::open(&f, &mut f.command(&["mcp"]));
    for (tool, arguments) in [
        ("ajob_status", json!({"workspace":"/"})),
        ("ajob_next", json!({})),
        ("ajob_next", json!({"id":""})),
        ("ajob_next", json!({"id":1})),
        ("ajob_next", json!({"id":"explicit","count":0})),
        ("ajob_next", json!({"id":"explicit","count":101})),
        ("ajob_next", json!({"id":"explicit","after":-1})),
        (
            "ajob_next",
            json!({"id":"explicit","after":8_210_266_790_400_u64}),
        ),
        ("ajob_next", json!({"id":"explicit","count":1.5})),
        ("ajob_next", json!({"id":"explicit","count":101.0})),
        ("ajob_next", json!({"id":"explicit","after":-1.0})),
        (
            "ajob_next",
            json!({"id":"explicit","after":8_210_266_790_400.0}),
        ),
        ("ajob_next", json!({"id":"explicit","after":1e300})),
        ("ajob_receipts", json!({"id":"explicit","limit":1})),
    ] {
        let message = server.fail(tool, arguments);
        assert!(message.starts_with(INVALID), "{message}");
    }
    for (after, count) in [
        // As floats these are 1800000000, 2 and 0.
        ("1800000000.0000000001", "2"),
        ("1800000000", "2.0000000000000000001"),
        ("1e-400", "2"),
    ] {
        server.send(&next_frame("7", after, count));
        let reply = server.reply();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let message = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(message.starts_with(INVALID), "{message}");
    }
    server.call("ajob_status", json!({}));
    server.close();
}

#[test]
fn a_refused_initialize_can_be_corrected() {
    let f = private();
    let mut server = Session::start(&f, &mut f.command(&["mcp"]));
    for (field, value) in [
        ("protocolVersion", json!(1)),
        ("capabilities", json!([])),
        ("clientInfo", json!("test")),
        ("clientInfo", json!({"name":"test"})),
        ("clientInfo", json!({"version":"1"})),
    ] {
        let mut missing = hello("2025-11-25");
        let mut wrong = missing.clone();
        missing.as_object_mut().unwrap().remove(field);
        wrong[field] = value;
        for params in [missing, wrong] {
            let reply = server.ask("initialize", params);
            assert_eq!(reply["error"]["code"], -32602, "{field}: {reply}");
        }
    }
    // This version requires batches, so the server offers another one.
    let reply = server.ask("initialize", hello("2025-03-26"));
    assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
    server.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    server.call("ajob_status", json!({}));
    server.close();
}

#[test]
fn stateless_requests_need_no_handshake() {
    const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
    const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
    const CLIENT: &str = "io.modelcontextprotocol/clientInfo";
    let f = private();
    let mut server = Session::start(&f, &mut f.command(&["mcp"]));
    for meta in [
        json!("2026-07-28"),
        json!({VERSION:"2026-07-28"}),
        json!({VERSION:"2026-07-28",CAPABILITIES:[]}),
        json!({VERSION:"2026-07-28",CAPABILITIES:{},CLIENT:{"name":"test"}}),
        json!({VERSION:20260728,CAPABILITIES:{}}),
        json!({CAPABILITIES:{}}),
    ] {
        let reply = server.ask("tools/list", json!({"_meta":meta}));
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
    let meta = json!({VERSION:"2026-07-28",CAPABILITIES:{}});
    let found = server.ask("server/discover", json!({"_meta":meta}));
    assert_eq!(
        found["result"],
        json!({
            "resultType":"complete", "ttlMs":3_600_000, "cacheScope":"public",
            "supportedVersions":["2026-07-28"],
            "capabilities":{"tools":{"listChanged":false}},
            "_meta":{"io.modelcontextprotocol/serverInfo":{
                "name":"ajob", "version":env!("CARGO_PKG_VERSION")
            }}
        })
    );
    let list = server.ask("tools/list", json!({"_meta":meta}));
    let mut list = list["result"].clone();
    for tool in list["tools"].as_array().unwrap() {
        assert!(tool["name"].is_string());
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
    list["tools"] = json!([]);
    assert_eq!(
        list,
        json!({"resultType":"complete","ttlMs":3_600_000,"cacheScope":"public","tools":[]})
    );
    let status = server.ask("tools/call", json!({"name":"ajob_status","_meta":meta}));
    assert_eq!(status["result"]["resultType"], "complete");
    assert_eq!(status["result"]["isError"], false);
    let other = server.ask("tools/list", json!({"_meta":{VERSION:"1999-01-01"}}));
    assert_eq!(other["error"]["code"], -32022);
    server.close();
}

#[test]
fn a_bad_start_is_refused_before_the_first_reply() {
    let f = private();
    let mut live = f.command(&["--live", "mcp"]);
    let out = live.stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("remove --live"));

    let out = Command::new(AJOB)
        .arg("--workspace")
        .arg(f.root().join("missing"))
        .arg("mcp")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
}

#[cfg(unix)]
#[test]
fn a_linked_workspace_is_refused_but_a_linked_parent_is_not() {
    use std::os::unix::fs::symlink;
    let f = private();
    let temp = tempfile::tempdir().unwrap();
    let link = temp.path().join("link");
    symlink(f.root(), &link).unwrap();
    for slash in ["", "/", "/."] {
        let out = Command::new(AJOB)
            .arg("--workspace")
            .arg(format!("{}{slash}", link.display()))
            .arg("mcp")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(message.contains("refusing a linked workspace"), "{message}");
    }

    // Below a linked parent it starts, until that link leads elsewhere.
    let other = private();
    let away = tempfile::tempdir().unwrap();
    let real = away.path().join("real");
    let name = f.root().file_name().unwrap();
    fs::create_dir(&real).unwrap();
    fs::create_dir(away.path().join("fake")).unwrap();
    let parent = away.path().join("parent");
    symlink(&real, &parent).unwrap();
    fs::rename(f.root(), real.join(name)).unwrap();
    fs::rename(other.root(), away.path().join("fake").join(name)).unwrap();
    let mut command = Command::new(AJOB);
    command.arg("--workspace").arg(parent.join(name)).arg("mcp");
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Session {
        input: child.stdin.take(),
        output: BufReader::new(child.stdout.take().unwrap()),
        child,
        private: vec![SECRET.into()],
    };
    server.ask("initialize", hello("2025-11-25"));
    server.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    server.call("ajob_receipts", json!({"id":"explicit"}));
    fs::remove_file(&parent).unwrap();
    symlink(away.path().join("fake"), &parent).unwrap();
    let message = server.fail("ajob_receipts", json!({"id":"explicit"}));
    assert!(message.starts_with("Workspace moved"), "{message}");
    server.close();
    fs::rename(real.join(name), f.root()).unwrap();
    fs::rename(away.path().join("fake").join(name), other.root()).unwrap();
}

#[cfg(unix)]
#[test]
fn a_state_file_that_would_block_fails_the_call() {
    let f = private();
    fs::remove_file(f.root().join(SCHEDULER)).unwrap();
    let made = Command::new("mkfifo")
        .arg(f.root().join(SCHEDULER))
        .status();
    assert!(made.unwrap().success());
    let mut server = Session::open(&f, &mut f.command(&["mcp"]));
    server.fail("ajob_status", json!({}));
    server.close();
}

#[cfg(unix)]
#[test]
fn a_workspace_replaced_by_a_link_is_not_followed() {
    let f = private();
    let mut server = Session::open(&f, &mut f.command(&["mcp"]));
    server.call("ajob_status", json!({}));
    let moved = tempfile::tempdir().unwrap();
    let target = moved.path().join("workspace");
    fs::rename(f.root(), &target).unwrap();
    std::os::unix::fs::symlink(&target, f.root()).unwrap();
    let message = server.fail("ajob_status", json!({}));
    assert!(message.starts_with("Workspace moved"), "{message}");
    fs::remove_file(f.root()).unwrap();
    fs::rename(&target, f.root()).unwrap();
    server.call("ajob_status", json!({}));
    server.close();
}

#[cfg(unix)]
#[test]
fn another_workspace_at_the_same_path_is_not_read() {
    let f = private();
    let other = private();
    let away = tempfile::tempdir().unwrap();
    let saved = away.path().join("workspace");
    let mut server = Session::open(&f, &mut f.command(&["mcp"]));
    server.call("ajob_status", json!({}));

    fs::rename(f.root(), &saved).unwrap();
    fs::rename(other.root(), f.root()).unwrap();
    let message = server.fail("ajob_status", json!({}));
    assert!(message.starts_with("Workspace moved"), "{message}");
    fs::rename(f.root(), other.root()).unwrap();
    fs::rename(&saved, f.root()).unwrap();
    server.call("ajob_status", json!({}));

    // Swap it while a call waits for the lock of the first directory. The call
    // then gets that lock, but the path leads to the other workspace.
    for link in [false, true] {
        let holder = f.hold_workspace();
        server.send_call("ajob_status", json!({}));
        std::thread::sleep(Duration::from_millis(500));
        fs::rename(f.root(), &saved).unwrap();
        if link {
            std::os::unix::fs::symlink(other.root(), f.root()).unwrap();
        } else {
            fs::rename(other.root(), f.root()).unwrap();
        }
        drop(holder);
        let reply = server.reply();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("Workspace moved"), "{text}");
        if link {
            fs::remove_file(f.root()).unwrap();
        } else {
            fs::rename(f.root(), other.root()).unwrap();
        }
        fs::rename(&saved, f.root()).unwrap();
        server.call("ajob_status", json!({}));
    }
    server.close();
}
