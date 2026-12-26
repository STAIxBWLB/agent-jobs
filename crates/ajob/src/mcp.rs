//! Read-only MCP over stdio. Nothing else may write to stdout.
use super::{Adapter, LAST_INSTANT, Scheduler};
use ajob_core::{Backend, Busy, Receipt, Workspace};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::{File, Metadata},
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const STATUS: &str = "ajob_status";
const NEXT: &str = "ajob_next";
const RECEIPTS: &str = "ajob_receipts";
const TOOLS: [(&str, &str); 3] = [
    (
        STATUS,
        "Report every job: confirmed, deferred or drifted, with a diagnosis of its registration, \
         latest due fire and verification. Times are Unix seconds.",
    ),
    (
        NEXT,
        "List the next calendar occurrences of one job in Unix seconds, whether or not the job is \
         enabled or registered.",
    ),
    (
        RECEIPTS,
        "List the latest 20 run receipts of one job, newest first. Times are Unix seconds.",
    ),
];
const RECEIPT_LIMIT: usize = 20;
/// Runs take the lock briefly. Only a live change can hold it for longer.
const LOCK_WAIT: Duration = Duration::from_secs(2);

pub fn manifest() -> Value {
    let tools: Vec<_> = TOOLS
        .iter()
        .map(|(name, _)| json!({"name":name, "readOnly":true}))
        .collect();
    json!({
        "version":env!("CARGO_PKG_VERSION"),
        "mcp":{"server":"ajob", "shared":false, "tools":tools}
    })
}

fn list() -> Value {
    let id = json!({"type":"string", "minLength":1, "description":"Job ID from ajob_status."});
    let tools: Vec<_> = TOOLS
        .iter()
        .map(|&(name, description)| {
            let mut schema = json!({"type":"object","properties":{},"additionalProperties":false});
            if name != STATUS {
                schema["properties"]["id"] = id.clone();
                schema["required"] = json!(["id"]);
            }
            if name == NEXT {
                schema["properties"]["after"] = json!({
                    "type":"integer", "minimum":0, "maximum":LAST_INSTANT,
                    "description":"Unix seconds. Now when absent."
                });
                schema["properties"]["count"] =
                    json!({"type":"integer", "minimum":1, "maximum":100, "default":5});
            }
            json!({
                "name":name, "description":description, "inputSchema":schema,
                "annotations":{"readOnlyHint":true, "destructiveHint":false, "openWorldHint":false}
            })
        })
        .collect();
    json!({"tools":tools})
}

#[derive(Clone, Copy)]
struct RpcError(i32, &'static str);

const INVALID_PARAMS: RpcError = RpcError(
    -32602,
    "Invalid parameters. Check the method and tool input schema.",
);
const INVALID_REQUEST: RpcError = RpcError(
    -32600,
    "Invalid request. Check JSON-RPC 2.0 and session initialization.",
);
const PARSE_ERROR: RpcError = RpcError(
    -32700,
    "Invalid JSON frame. Send one JSON object per line up to 1 MiB.",
);
const UNKNOWN_METHOD: RpcError = RpcError(
    -32601,
    "Method not found. Check the advertised capabilities.",
);

impl RpcError {
    fn response(self, id: &Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"error":{"code":self.0,"message":self.1}})
    }
}

/// JSON Schema counts `5.0` and `5e0` as integers. No accepted value is large
/// enough to lose precision as a float.
fn integer(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let number = value.as_f64()?;
        let exact = number.fract() == 0.0 && (0.0..=LAST_INSTANT as f64).contains(&number);
        exact.then_some(number as u64)
    })
}

/// A tool call whose arguments fit the schema.
enum Query<'a> {
    Status,
    Next(&'a str, Option<u64>, usize),
    Receipts(&'a str),
}

impl<'a> Query<'a> {
    fn parse(params: &'a Value) -> Option<Self> {
        let known = |value: &Value, allowed: &[&str]| {
            value
                .as_object()
                .is_some_and(|map| map.keys().all(|key| allowed.contains(&key.as_str())))
        };
        if !known(params, &["name", "arguments", "_meta"]) {
            return None;
        }
        let args = params.get("arguments");
        let get = |key| args.and_then(|args| args.get(key));
        let fits = |allowed: &[&str]| args.is_none_or(|args| known(args, allowed));
        let id = || get("id")?.as_str().filter(|id| !id.is_empty());
        match params["name"].as_str()? {
            STATUS if fits(&[]) => Some(Query::Status),
            NEXT if fits(&["id", "after", "count"]) => {
                let after = match get("after") {
                    Some(after) => Some(integer(after).filter(|at| *at <= LAST_INSTANT)?),
                    None => None,
                };
                let count = match get("count") {
                    Some(count) => integer(count).filter(|n| (1..=100).contains(n))?,
                    None => 5,
                };
                Some(Query::Next(id()?, after, count as usize))
            }
            RECEIPTS if fits(&["id"]) => Some(Query::Receipts(id()?)),
            _ => None,
        }
    }

    /// Hold the workspace only while reading it.
    fn answer(&self, root: &Path, simulated: Scheduler) -> Result<Value> {
        let workspace = Workspace::lock_within(root, LOCK_WAIT)?;
        // Read for each call, because a first live installation changes it.
        let backend = workspace.backend()?;
        let adapter = Adapter {
            scheduler: match backend {
                Some(Backend::Launchd) => Scheduler::Launchd,
                Some(Backend::Systemd) => Scheduler::Systemd,
                None => simulated,
            },
            live: backend.is_some(),
        };
        let mut result = match *self {
            Query::Status => {
                ensure!(
                    !adapter.live || adapter.scheduler.native(),
                    "live scheduler unsupported on this platform"
                );
                let mut report = workspace.diagnose(&adapter)?;
                for id in std::mem::take(&mut report.errors) {
                    let reason = format!(
                        "cannot check the registration, run ajob --workspace .{} --scheduler {} \
                         doctor there",
                        if adapter.live { " --live" } else { "" },
                        adapter.scheduler.name()
                    );
                    report.drift.insert(id, reason);
                }
                json!(report)
            }
            Query::Next(id, after, count) => {
                let after = match after {
                    Some(after) => after,
                    None => SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
                };
                json!({"id":id, "after":after, "runs":workspace.next_runs(id, after, count)?})
            }
            Query::Receipts(id) => {
                let rows = workspace.receipts(id, RECEIPT_LIMIT)?;
                json!({"id":id, "receipts":rows.iter().map(public).collect::<Vec<_>>()})
            }
        };
        result["mode"] = json!(if adapter.live { "live" } else { "simulated" });
        result["scheduler"] = json!(adapter.scheduler.name());
        Ok(result)
    }
}

/// What to tell the client. The error itself can name a local path.
fn failure(error: &anyhow::Error) -> &'static str {
    if error.is::<Busy>() {
        return "Workspace busy. Another ajob process holds it, retry later.";
    }
    match error.to_string().as_str() {
        "unknown job" => "Unknown job. Check the job ID with ajob_status.",
        "date out of range" => "Too few occurrences after that time. Use an earlier time.",
        _ => {
            "Cannot read this workspace. Run ajob --workspace . doctor there for the reason, with \
             the --live and --scheduler flags of its installation."
        }
    }
}

/// The fields a client may see. `owner` and `child` identify processes.
fn public(row: &Receipt) -> Value {
    json!({
        "runId":row.run_id, "requestId":row.request_id, "source":row.source,
        "jobRevision":row.job_revision, "scheduledFireAt":row.scheduled_fire_at,
        "admittedAt":row.admitted_at, "startedAt":row.started_at, "finishedAt":row.finished_at,
        "processOutcome":row.process_outcome, "exitCode":row.exit_code,
        "verificationOutcome":row.verification_outcome, "ledgerRecorded":row.ledger_recorded,
        "coalescedInto":row.coalesced_into, "steps":row.steps
    })
}

/// The directory the server was started on.
struct Home {
    root: PathBuf,
    // Kept open, so that its identity cannot be reused.
    dir: File,
}

impl Home {
    fn open(root: &Path) -> Result<Self> {
        let root = root
            .canonicalize()
            .context("open the workspace directory")?;
        ensure!(root.is_dir(), "workspace must be a directory");
        let dir = File::open(&root)?;
        Ok(Self { root, dir })
    }

    /// Whether the path still names that directory and passes no link.
    fn in_place(&self) -> bool {
        let same = || -> io::Result<bool> {
            Ok(self.root.canonicalize()? == self.root
                && identity(&self.root.metadata()?) == identity(&self.dir.metadata()?))
        };
        same().unwrap_or(false)
    }
}

#[cfg(unix)]
fn identity(meta: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

/// Locking a workspace already fails here.
#[cfg(not(unix))]
fn identity(_: &Metadata) {}

fn call(home: &Home, simulated: Scheduler, params: &Value) -> Result<Value, RpcError> {
    const MOVED: &str =
        "Workspace moved or unavailable. Check the directory and restart the server.";
    let query = Query::parse(params).ok_or(INVALID_PARAMS)?;
    let result = if home.in_place() {
        let answer = query.answer(&home.root, simulated);
        // The directory can be replaced during the wait for the lock or the
        // read, and then the answer is about another workspace.
        if home.in_place() {
            answer.map_err(|error| failure(&error))
        } else {
            Err(MOVED)
        }
    } else {
        Err(MOVED)
    };
    Ok(match result {
        Ok(data) => json!({
            "content":[{"type":"text","text":data.to_string()}],
            "structuredContent":data, "isError":false
        }),
        Err(message) => json!({
            "content":[{"type":"text","text":message}],
            "isError":true
        }),
    })
}

const STATELESS: &str = "2026-07-28";
/// Without 2025-03-26, the only version that requires JSON-RPC batches.
const LEGACY: [&str; 3] = ["2025-11-25", "2025-06-18", "2024-11-05"];
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const CLIENT_KEY: &str = "io.modelcontextprotocol/clientInfo";

fn is_client(info: &Value) -> bool {
    info["name"].is_string() && info["version"].is_string()
}

#[derive(PartialEq)]
enum Phase {
    New,
    Initializing,
    Ready,
}

struct Server {
    home: Home,
    simulated: Scheduler,
    phase: Phase,
}

impl Server {
    fn dispatch(&mut self, request: &Value) -> Option<Value> {
        let Some(method) = request["method"].as_str() else {
            return Some(INVALID_REQUEST.response(&Value::Null));
        };
        if request["jsonrpc"] != "2.0"
            || request.get("result").is_some()
            || request.get("error").is_some()
        {
            return Some(INVALID_REQUEST.response(&Value::Null));
        }
        let empty = json!({});
        let params = request.get("params").unwrap_or(&empty);
        let Some(id) = request.get("id") else {
            // Notifications never receive replies or invoke tools.
            if method == "notifications/initialized"
                && self.phase == Phase::Initializing
                && params.is_object()
            {
                self.phase = Phase::Ready;
            }
            return None;
        };
        if !(id.is_string() || id.as_f64().is_some_and(|id| id.fract() == 0.0)) {
            return Some(INVALID_REQUEST.response(&Value::Null));
        }
        if !params.is_object() {
            return Some(INVALID_PARAMS.response(id));
        }
        let meta = params.get("_meta").unwrap_or(&empty);
        let complete =
            meta[CAPABILITIES_KEY].is_object() && meta.get(CLIENT_KEY).is_none_or(is_client);
        let stateless = match meta.get(VERSION_KEY) {
            None if meta.is_object() && meta.get(CAPABILITIES_KEY).is_none() => false,
            Some(version) if version == STATELESS && complete => true,
            Some(version) if version.is_string() && version != STATELESS => {
                return Some(json!({"jsonrpc":"2.0","id":id,"error":{
                    "code":-32022,
                    "message":concat!(
                        "Unsupported protocol version. Retry with a supported version from ",
                        "data.supported or initialize without the version in _meta."
                    ),
                    "data":{"supported":[STATELESS],"requested":version}
                }}));
            }
            _ => return Some(INVALID_PARAMS.response(id)),
        };
        Some(match self.result(method, params, stateless) {
            Ok(mut value) => {
                if stateless {
                    value["resultType"] = json!("complete");
                }
                json!({"jsonrpc":"2.0","id":id,"result":value})
            }
            Err(error) => error.response(id),
        })
    }

    fn result(&mut self, method: &str, params: &Value, stateless: bool) -> Result<Value, RpcError> {
        let info = json!({"name":"ajob","version":env!("CARGO_PKG_VERSION")});
        let capabilities = json!({"tools":{"listChanged":false}});
        match method {
            "ping" => Ok(json!({})),
            "server/discover" if stateless => Ok(json!({
                "supportedVersions":[STATELESS],"capabilities":capabilities,
                "_meta":{"io.modelcontextprotocol/serverInfo":info}
            })),
            "initialize" if stateless || self.phase != Phase::New => Err(INVALID_REQUEST),
            "initialize" => {
                let requested = params["protocolVersion"].as_str().ok_or(INVALID_PARAMS)?;
                if !params["capabilities"].is_object() || !is_client(&params["clientInfo"]) {
                    return Err(INVALID_PARAMS);
                }
                let version = if LEGACY.contains(&requested) {
                    requested
                } else {
                    LEGACY[0]
                };
                self.phase = Phase::Initializing;
                Ok(json!({
                    "protocolVersion":version, "capabilities":capabilities, "serverInfo":info
                }))
            }
            "tools/list" | "tools/call" if !stateless && self.phase != Phase::Ready => {
                Err(INVALID_REQUEST)
            }
            "tools/list" => Ok(list()),
            "tools/call" => call(&self.home, self.simulated, params),
            _ => Err(UNKNOWN_METHOD),
        }
    }
}

/// Serve one client until it closes stdin. `simulated` is the scheduler to
/// assume while the workspace has a simulated inventory.
pub fn run(root: &Path, simulated: Scheduler) -> Result<()> {
    const MAX_FRAME: u64 = 1024 * 1024;
    let mut server = Server {
        home: Home::open(root)?,
        simulated,
        phase: Phase::New,
    };
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut frame = Vec::new();
    loop {
        frame.clear();
        // Reserve room for either LF or CRLF outside the payload limit.
        let n = input
            .by_ref()
            .take(MAX_FRAME + 2)
            .read_until(b'\n', &mut frame)?;
        if n == 0 {
            return Ok(());
        }
        let payload = frame
            .strip_suffix(b"\r\n")
            .or_else(|| frame.strip_suffix(b"\n"))
            .unwrap_or(&frame);
        let response = if payload.len() as u64 > MAX_FRAME {
            // Discard the whole line. A suffix cannot start another request.
            if !frame.ends_with(b"\n") {
                input.skip_until(b'\n')?;
            }
            PARSE_ERROR.response(&Value::Null)
        } else {
            match serde_json::from_slice(payload) {
                Ok(request) => match server.dispatch(&request) {
                    Some(response) => response,
                    None => continue,
                },
                Err(_) => PARSE_ERROR.response(&Value::Null),
            }
        };
        writeln!(output, "{response}")?;
        output.flush()?;
    }
}
