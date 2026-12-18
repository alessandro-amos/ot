//! One running language server for one language: initialize handshake, readiness wait, and the
//! open documents kept in sync with the disk (other agents edit files while it runs).

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::lang::Language;
use crate::rpc::{Connection, Status};
use crate::text::path_to_uri;

/// Servers that do not report `experimental/serverStatus` count as ready once they have shown no
/// open progress for this long after `initialized`.
const GRACE: Duration = Duration::from_millis(500);

pub struct Session {
    pub language: Language,
    conn: Connection,
    initialized: Instant,
    request_timeout: Duration,
    /// The server's `capabilities` from `initialize`.
    capabilities: Value,
    /// Open documents by URI.
    docs: Mutex<HashMap<String, Doc>>,
}

/// An open document as last sent to the server.
struct Doc {
    path: PathBuf,
    version: i32,
    stamp: Option<Stamp>,
    hash: u64,
}

/// Modification time and size: a cheap "changed on disk?" check before reading.
type Stamp = (Option<SystemTime>, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.modified().ok(), m.len()))
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn did_change(uri: &str, version: i32, text: &str) -> (&'static str, Value) {
    let params = json!({
        "textDocument": {"uri": uri, "version": version},
        "contentChanges": [{"text": text}],
    });
    ("textDocument/didChange", params)
}

impl Session {
    /// Spawns the server in `root` and runs `initialize` / `initialized`.
    ///
    /// # Errors
    /// The server cannot start or rejects `initialize`.
    pub async fn start(
        language: &Language,
        root: &Path,
        request_timeout: Duration,
    ) -> Result<Self, String> {
        let root_uri = path_to_uri(root);
        let name = root
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let folders = json!([{"uri": root_uri, "name": name}]);
        let answer = language.clone();
        let conn = Connection::spawn(&language.command, root, folders.clone(), move |section| {
            answer.configuration(section)
        })?;
        let params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "rootPath": root,
            "workspaceFolders": folders,
            "initializationOptions": language.settings,
            "capabilities": {
                "general": {"positionEncodings": ["utf-16"]},
                "workspace": {"configuration": true, "workspaceFolders": true, "symbol": {}},
                "textDocument": {
                    "synchronization": {"didSave": false},
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "callHierarchy": {},
                    "definition": {"linkSupport": true},
                    "declaration": {"linkSupport": true},
                    "typeDefinition": {"linkSupport": true},
                    "references": {},
                },
                "window": {"workDoneProgress": true},
                "experimental": {"serverStatusNotification": true},
            },
        });
        let initialized = conn
            .request("initialize", params, request_timeout)
            .await
            .map_err(|e| format!("`{}` {e}", conn.program()))?;
        let capabilities = initialized.get("capabilities").cloned().unwrap_or_default();
        conn.notify("initialized", json!({}), request_timeout)
            .await?;
        Ok(Self {
            language: language.clone(),
            conn,
            initialized: Instant::now(),
            request_timeout,
            capabilities,
            docs: Mutex::default(),
        })
    }

    /// Whether the server announced `provider` (e.g. `declarationProvider`) in `initialize`.
    #[must_use]
    pub fn supports(&self, provider: &str) -> bool {
        self.capabilities
            .get(provider)
            .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)))
    }

    #[must_use]
    pub fn alive(&self) -> bool {
        self.conn.alive()
    }

    /// Waits until the server has finished indexing, at most `timeout`.
    ///
    /// # Errors
    /// The server exited, or is still busy after `timeout`.
    pub async fn ready(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut status = self.conn.status();
        loop {
            let ready = {
                let s = status.borrow_and_update();
                if !s.alive {
                    return Err(format!(
                        "{}; the next call restarts it",
                        self.conn.exit_reason()
                    ));
                }
                self.is_ready(&s)
            };
            if ready {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "`{}` still indexing after {}s; retry shortly (it keeps indexing)",
                    self.conn.program(),
                    timeout.as_secs()
                ));
            }
            // Wake on any status change, and at least every 100 ms for the grace period.
            let wait = (deadline - now).min(Duration::from_millis(100));
            let _ = tokio::time::timeout(wait, status.changed()).await;
        }
    }

    fn is_ready(&self, s: &Status) -> bool {
        match s.quiescent {
            Some(q) => q,
            None if self.language.reports_status => false,
            None => s.progress.is_empty() && self.initialized.elapsed() >= GRACE,
        }
    }

    fn docs(&self) -> MutexGuard<'_, HashMap<String, Doc>> {
        self.docs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Re-sends every open document whose size or modification time changed on disk, and closes
    /// the ones that are gone, so answers never come from stale copies. Servers index a change in
    /// the background (clangd), so a changed document's outline is then requested: servers answer
    /// it from the new version, which also lands it in their workspace index.
    ///
    /// # Errors
    /// The server is gone or stopped reading.
    pub async fn refresh(&self) -> Result<(), String> {
        let mut messages = Vec::new();
        let mut changed = Vec::new();
        self.docs().retain(|uri, doc| {
            let now = stamp(&doc.path);
            if now.is_some() && now == doc.stamp {
                return true;
            }
            let Some(text) = now.and_then(|_| std::fs::read_to_string(&doc.path).ok()) else {
                let params = json!({"textDocument": {"uri": uri}});
                messages.push(("textDocument/didClose", params));
                return false;
            };
            doc.stamp = now;
            let h = hash(&text);
            if h != doc.hash {
                doc.hash = h;
                doc.version += 1;
                messages.push(did_change(uri, doc.version, &text));
                changed.push(uri.clone());
            }
            true
        });
        for (method, params) in messages {
            self.conn
                .notify(method, params, self.request_timeout)
                .await?;
        }
        for uri in changed {
            let params = json!({"textDocument": {"uri": uri}});
            self.request::<Value>("textDocument/documentSymbol", params)
                .await?;
        }
        Ok(())
    }

    /// Opens `path` in the server, or re-sends it when its content changed on disk since.
    /// Returns its URI and text.
    ///
    /// # Errors
    /// Unreadable file; the server is gone or stopped reading.
    pub async fn sync(&self, path: &Path, language_id: &str) -> Result<(String, String), String> {
        let before = stamp(path);
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let uri = path_to_uri(path);
        let h = hash(&text);
        let message = {
            let mut docs = self.docs();
            match docs.get_mut(&uri) {
                Some(doc) if doc.hash == h => {
                    doc.stamp = before;
                    None
                }
                Some(doc) => {
                    doc.stamp = before;
                    doc.hash = h;
                    doc.version += 1;
                    Some(did_change(&uri, doc.version, &text))
                }
                None => {
                    let doc = Doc {
                        path: path.to_owned(),
                        version: 1,
                        stamp: before,
                        hash: h,
                    };
                    docs.insert(uri.clone(), doc);
                    let params = json!({"textDocument": {
                        "uri": uri, "languageId": language_id, "version": 1, "text": text,
                    }});
                    Some(("textDocument/didOpen", params))
                }
            }
        };
        if let Some((method, params)) = message {
            self.conn
                .notify(method, params, self.request_timeout)
                .await?;
        }
        Ok((uri, text))
    }

    /// Sends a request and decodes its result (`null` → `T::default()` via `Option`).
    ///
    /// # Errors
    /// The server failed the request, exited, timed out, or sent an unexpected shape.
    pub async fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, String> {
        let value = self
            .conn
            .request(method, params, self.request_timeout)
            .await?;
        serde_json::from_value(value).map_err(|e| format!("{method}: unexpected answer: {e}"))
    }
}
