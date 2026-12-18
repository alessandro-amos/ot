//! JSON-RPC 2.0 with a language server over its stdio: `Content-Length` framing, request/response
//! matching, replies to the server's own requests, and the readiness signals it sends.
//!
//! Plain threads own the pipes (a writer fed by a bounded channel, a reader for stdout, one for
//! stderr), so a server that stops reading never blocks the async runtime: a request's timeout
//! covers its write, and a write that stalls past it gets the server killed (the next call starts
//! a new one).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

/// Stderr lines kept to explain a crash.
const STDERR_TAIL: usize = 8;
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);
/// Messages queued for the writer thread.
const OUTBOX: usize = 64;

/// `Content-Length` header + body.
#[must_use]
pub fn frame(body: &[u8]) -> Vec<u8> {
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(body);
    out
}

/// Reads one framed message; `Ok(None)` at a clean end of stream.
///
/// # Errors
/// I/O errors, a missing `Content-Length`, or a body that is not JSON.
pub fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return if length.is_none() {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let length = length.ok_or_else(|| io::Error::other("message without Content-Length"))?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(io::Error::other)
}

/// What the server has said about its own progress.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub alive: bool,
    /// rust-analyzer's `experimental/serverStatus`: `None` until the first one arrives.
    pub quiescent: Option<bool>,
    /// Open `$/progress` tokens (work the server reported as begun and not yet ended).
    pub progress: HashSet<String>,
}

type Reply = Result<Value, String>;

/// One framed message for the writer thread; `written` is told once it is fully in the pipe.
struct Outgoing {
    bytes: Vec<u8>,
    written: Option<oneshot::Sender<()>>,
}
type Configure = Box<dyn Fn(Option<&str>) -> Value + Send + Sync>;

struct Shared {
    program: String,
    /// `None` once the connection is shutting down (closing it lets the writer end stdin).
    outbox: Mutex<Option<mpsc::Sender<Outgoing>>>,
    pending: Mutex<HashMap<i64, oneshot::Sender<Reply>>>,
    status: watch::Sender<Status>,
    stderr: Mutex<VecDeque<String>>,
    /// Answers `workspace/configuration`, given the requested section.
    configuration: Configure,
    folders: Value,
}

/// A running language server process.
pub struct Connection {
    shared: Arc<Shared>,
    next_id: AtomicI64,
    child: Mutex<Child>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Connection {
    /// Spawns `argv` in `cwd` and starts the reader threads.
    ///
    /// # Errors
    /// The program cannot be started.
    pub fn spawn(
        argv: &[String],
        cwd: &std::path::Path,
        folders: Value,
        configuration: impl Fn(Option<&str>) -> Value + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let (program, rest) = argv.split_first().ok_or("empty language server command")?;
        let mut child = ot_core::sys::std_command(program)
            .args(rest)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => format!("`{program}` not found on PATH"),
                _ => format!("cannot start `{program}`: {e}"),
            })?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (outbox, queue) = mpsc::channel(OUTBOX);
        if let Some(stdin) = stdin {
            std::thread::spawn(move || write_loop(stdin, queue));
        }
        let shared = Arc::new(Shared {
            program: program.clone(),
            outbox: Mutex::new(Some(outbox)),
            pending: Mutex::default(),
            status: watch::Sender::new(Status {
                alive: true,
                ..Status::default()
            }),
            stderr: Mutex::default(),
            configuration: Box::new(configuration),
            folders,
        });
        if let Some(out) = stdout {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || shared.read_loop(BufReader::new(out)));
        }
        if let Some(err) = stderr {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || shared.stderr_loop(BufReader::new(err)));
        }
        Ok(Self {
            shared,
            next_id: AtomicI64::new(1),
            child: Mutex::new(child),
        })
    }

    #[must_use]
    pub fn program(&self) -> &str {
        &self.shared.program
    }

    #[must_use]
    pub fn status(&self) -> watch::Receiver<Status> {
        self.shared.status.subscribe()
    }

    #[must_use]
    pub fn alive(&self) -> bool {
        self.shared.status.borrow().alive
    }

    /// Why the server is gone, with the last line it wrote to stderr.
    #[must_use]
    pub fn exit_reason(&self) -> String {
        self.shared.exit_reason()
    }

    /// Sends a notification; done once it is fully written.
    ///
    /// # Errors
    /// The server is gone, or stopped reading for `timeout` (then it is killed).
    pub async fn notify(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), String> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.write(&message, tokio::time::Instant::now() + timeout)
            .await
    }

    /// Sends a request and waits for its result (`null` included). `timeout` covers writing the
    /// request and waiting for the answer.
    ///
    /// # Errors
    /// The server answered with an error, exited, did not answer within `timeout`, or stopped
    /// reading (then it is killed).
    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Reply {
        let deadline = tokio::time::Instant::now() + timeout;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.shared.pending).insert(id, tx);
        let mut guard = Cancel {
            shared: &self.shared,
            id,
            armed: true,
        };
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.write(&message, deadline).await {
            guard.armed = false;
            lock(&self.shared.pending).remove(&id);
            return Err(format!("{method}: {e}"));
        }
        let reply = tokio::time::timeout_at(deadline, rx).await;
        guard.armed = false;
        match reply {
            Ok(Ok(reply)) => reply.map_err(|e| format!("{method}: {e}")),
            Ok(Err(_)) => Err(self.exit_reason()),
            Err(_) => {
                lock(&self.shared.pending).remove(&id);
                self.shared.post(
                    &json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": id}}),
                );
                Err(format!("{method}: no answer after {}s", timeout.as_secs()))
            }
        }
    }

    /// Queues `message` and waits until the writer has put all of it in the pipe.
    async fn write(&self, message: &Value, deadline: tokio::time::Instant) -> Result<(), String> {
        let body = serde_json::to_vec(message).map_err(|e| e.to_string())?;
        let outbox = lock(&self.shared.outbox).clone();
        let outbox = outbox.ok_or_else(|| self.exit_reason())?;
        let (written, done) = oneshot::channel();
        let outgoing = Outgoing {
            bytes: frame(&body),
            written: Some(written),
        };
        let sent = tokio::time::timeout_at(deadline, async {
            outbox.send(outgoing).await.is_ok() && done.await.is_ok()
        })
        .await;
        match sent {
            Ok(true) => Ok(()),
            Ok(false) => Err(self.exit_reason()),
            Err(_) => {
                self.kill();
                Err(format!(
                    "`{}` stopped reading its input; killed it, the next call restarts it",
                    self.program()
                ))
            }
        }
    }

    /// Kills the server now; its reader marks it dead and fails pending requests.
    pub fn kill(&self) {
        self.shared.status.send_modify(|s| s.alive = false);
        let _ = lock(&self.child).kill();
    }
}

fn write_loop(mut stdin: ChildStdin, mut queue: mpsc::Receiver<Outgoing>) {
    while let Some(out) = queue.blocking_recv() {
        if stdin
            .write_all(&out.bytes)
            .and_then(|()| stdin.flush())
            .is_err()
        {
            break;
        }
        if let Some(written) = out.written {
            let _ = written.send(());
        }
    }
}

/// Forgets a request whose caller went away (the tool call was cancelled).
struct Cancel<'a> {
    shared: &'a Shared,
    id: i64,
    armed: bool,
}

impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        if self.armed && lock(&self.shared.pending).remove(&self.id).is_some() {
            self.shared.post(
                &json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": self.id}}),
            );
        }
    }
}

impl Drop for Connection {
    /// `shutdown` + `exit`, close stdin, give the server a moment, then kill it.
    fn drop(&mut self) {
        if self.alive() {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            self.shared
                .post(&json!({"jsonrpc": "2.0", "id": id, "method": "shutdown"}));
            self.shared
                .post(&json!({"jsonrpc": "2.0", "method": "exit"}));
        }
        // Closing the channel lets the writer drain it and drop stdin (the server sees EOF).
        lock(&self.shared.outbox).take();
        let mut child = lock(&self.child);
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        while Instant::now() < deadline {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Shared {
    /// Queues a message without waiting (replies, cancellations, shutdown); dropped when the
    /// queue is full, which only happens when the server has stopped reading.
    fn post(&self, message: &Value) {
        let Ok(body) = serde_json::to_vec(message) else {
            return;
        };
        if let Some(outbox) = lock(&self.outbox).as_ref() {
            let _ = outbox.try_send(Outgoing {
                bytes: frame(&body),
                written: None,
            });
        }
    }

    fn exit_reason(&self) -> String {
        let tail = lock(&self.stderr);
        match tail.back() {
            Some(line) => format!("`{}` exited: {line}", self.program),
            None => format!("`{}` exited", self.program),
        }
    }

    fn read_loop(&self, mut out: impl BufRead) {
        while let Ok(Some(message)) = read_message(&mut out) {
            self.dispatch(message);
        }
        self.status.send_modify(|s| s.alive = false);
        let reason = self.exit_reason();
        for (_, tx) in lock(&self.pending).drain() {
            let _ = tx.send(Err(reason.clone()));
        }
    }

    fn stderr_loop(&self, err: impl BufRead) {
        for line in err.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let mut tail = lock(&self.stderr);
            if tail.len() == STDERR_TAIL {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    }

    fn dispatch(&self, mut message: Value) {
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let id = message.get_mut("id").map(Value::take);
        match (id, method) {
            (Some(id), Some(method)) => self.answer(id, &method, message.get("params")),
            (Some(Value::Number(id)), None) => {
                let Some(tx) = id.as_i64().and_then(|id| lock(&self.pending).remove(&id)) else {
                    return;
                };
                let reply = match message.get_mut("error") {
                    Some(error) => Err(error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("error without message")
                        .to_owned()),
                    None => Ok(message
                        .get_mut("result")
                        .map(Value::take)
                        .unwrap_or_default()),
                };
                let _ = tx.send(reply);
            }
            (None, Some(method)) => self.notified(&method, message.get("params")),
            _ => {}
        }
    }

    /// Requests from the server: configuration, progress tokens, capability registration.
    fn answer(&self, id: Value, method: &str, params: Option<&Value>) {
        let result = match method {
            "workspace/configuration" => {
                let items = params
                    .and_then(|p| p.get("items"))
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                Value::Array(
                    items
                        .iter()
                        .map(|item| {
                            (self.configuration)(item.get("section").and_then(Value::as_str))
                        })
                        .collect(),
                )
            }
            "workspace/workspaceFolders" => self.folders.clone(),
            "window/workDoneProgress/create"
            | "client/registerCapability"
            | "client/unregisterCapability"
            | "window/showMessageRequest"
            | "workspace/diagnostic/refresh"
            | "workspace/semanticTokens/refresh"
            | "workspace/inlayHint/refresh"
            | "workspace/codeLens/refresh" => Value::Null,
            _ => {
                let error = json!({"code": -32601, "message": format!("{method} not supported")});
                self.post(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
                return;
            }
        };
        self.post(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn notified(&self, method: &str, params: Option<&Value>) {
        let Some(params) = params else { return };
        match method {
            "experimental/serverStatus" => {
                let quiescent = params.get("quiescent").and_then(Value::as_bool);
                self.status.send_modify(|s| s.quiescent = quiescent);
            }
            "$/progress" => {
                let token = params
                    .get("token")
                    .map(Value::to_string)
                    .unwrap_or_default();
                match params.pointer("/value/kind").and_then(Value::as_str) {
                    Some("begin") => self.status.send_modify(|s| {
                        s.progress.insert(token);
                    }),
                    Some("end") => self.status.send_modify(|s| {
                        s.progress.remove(&token);
                    }),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}
