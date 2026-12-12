use std::fs::{self, DirBuilder};
use std::io::ErrorKind;
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use tungstenite::{Error as WsError, Message, WebSocket};
use uuid::Uuid;

use crate::codex_events::Events;
use crate::codex_launch::{LaunchOverrides, PANE_ENVIRONMENT};
use crate::config::Config;
use crate::paths::Paths;
use crate::provider::CommandSpec;
use crate::store::Store;
use crate::tmux::Tmux;

const START_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(25);

struct SocketDirectory {
    path: PathBuf,
    cleanup: bool,
}

impl Drop for SocketDirectory {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = fs::remove_file(self.path.join("relay.sock"));
            let _ = fs::remove_file(self.path.join("ready"));
            let _ = fs::remove_dir(&self.path);
        }
    }
}

pub(crate) struct Relay {
    child: Child,
    directory: Option<SocketDirectory>,
    detached: bool,
}

impl Relay {
    pub(crate) fn start(paths: &Paths, session_id: &str, command: &CommandSpec) -> Result<Self> {
        let directory = paths
            .state_dir
            .join(format!("cx-{}", Uuid::new_v4().simple()));
        DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .context("create private Codex relay directory")?;
        let guard = SocketDirectory {
            path: directory,
            cleanup: true,
        };
        let child = Command::new(std::env::current_exe()?)
            .process_group(0)
            .args(["_codex-relay", "--session", session_id, "--directory"])
            .arg(&guard.path)
            .envs(&command.env)
            .current_dir(&command.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .context("launch Codex relay")?;
        let mut relay = Self {
            child,
            directory: Some(guard),
            detached: false,
        };
        let deadline = Instant::now() + START_TIMEOUT;
        while !relay
            .directory
            .as_ref()
            .expect("owned relay directory")
            .path
            .join("ready")
            .exists()
        {
            if let Some(status) = relay.child.try_wait()? {
                bail!("Codex relay exited before becoming ready ({status})");
            }
            ensure!(Instant::now() < deadline, "Codex relay startup timed out");
            thread::sleep(POLL);
        }
        Ok(relay)
    }

    pub(crate) fn socket(&self) -> PathBuf {
        self.directory
            .as_ref()
            .expect("owned relay directory")
            .path
            .join("relay.sock")
    }

    pub(crate) fn detach(mut self) {
        // The relay owns the directory and survives runner re-exec with its TUI connection.
        if let Some(directory) = self.directory.as_mut() {
            directory.cleanup = false;
        }
        self.detached = true;
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if !self.detached {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub(crate) fn run(paths: &Paths, session_id: &str, directory: PathBuf) -> Result<()> {
    ensure!(
        directory.parent() == Some(paths.state_dir.as_path()),
        "Codex relay directory is outside WIPS state"
    );
    ensure!(
        directory
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("cx-"))
            .is_some_and(|id| Uuid::parse_str(id).is_ok()),
        "invalid Codex relay directory"
    );
    let directory_guard = SocketDirectory {
        path: directory,
        cleanup: true,
    };
    let directory = &directory_guard.path;
    let config = Config::load_or_create(paths)?;
    let store = Store::open(&paths.database)?;
    let session = store
        .get_session(session_id)?
        .context("Codex relay WIP does not exist")?;
    let agent = config.agent(&session.agent)?;
    let mut overrides = LaunchOverrides::parse(&agent.args)?;
    let mut environment = std::collections::BTreeMap::new();
    for key in PANE_ENVIRONMENT {
        if let Some(value) = std::env::var_os(key) {
            let value = value
                .into_string()
                .map_err(|_| anyhow::anyhow!("{key} must be valid UTF-8"))?;
            environment.insert(key.to_owned(), value);
        }
    }
    overrides.bind_environment(environment);
    let tmux = Tmux::new(
        &config.tmux.socket,
        &config.tmux.session,
        std::env::current_exe()?,
    );
    let mut backend_socket = ensure_backend(&agent.program)?;
    let socket = directory.join("relay.sock");
    let listener = UnixListener::bind(&socket).context("bind Codex relay socket")?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    fs::write(directory.join("ready"), [])?;
    let mut idle_since = Instant::now();
    let mut events = Events::new(session_id.to_owned(), session.agent_session_id, session.cwd);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                events.reconnect();
                if let Err(error) = connect(
                    stream,
                    &backend_socket,
                    &store,
                    &mut events,
                    &overrides,
                    &tmux,
                ) {
                    eprintln!("wips: Codex relay connection failed: {error:#}");
                    backend_socket = ensure_backend(&agent.program)?;
                }
                idle_since = Instant::now();
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if idle_since.elapsed() >= IDLE_TIMEOUT {
                    return Ok(());
                }
                thread::sleep(POLL);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("accept Codex terminal connection"),
        }
    }
}

fn ensure_backend(program: &str) -> Result<PathBuf> {
    let status = Command::new(program)
        .args(["app-server", "daemon", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .context("start shared Codex backend")?;
    ensure!(
        status.success(),
        "shared Codex backend startup failed ({status})"
    );
    let version = Command::new(program)
        .args(["app-server", "daemon", "version"])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("locate shared Codex backend")?;
    ensure!(
        version.status.success(),
        "shared Codex backend discovery failed"
    );
    let info: Value =
        serde_json::from_slice(&version.stdout).context("parse shared Codex backend status")?;
    let socket = info["socketPath"]
        .as_str()
        .context("shared Codex backend has no control socket")?;
    let socket = PathBuf::from(socket);
    ensure!(
        socket.is_absolute(),
        "Codex backend socket path must be absolute"
    );
    Ok(socket)
}

fn connect(
    stream: UnixStream,
    backend_socket: &Path,
    store: &Store,
    events: &mut Events,
    overrides: &LaunchOverrides,
    tmux: &Tmux,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut terminal = tungstenite::accept(stream).context("accept Codex WebSocket handshake")?;
    let stream = UnixStream::connect(backend_socket).context("connect to shared Codex backend")?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let (mut backend, _) = tungstenite::client("ws://127.0.0.1/", stream)
        .context("connect Codex backend WebSocket")?;
    terminal.get_mut().set_read_timeout(Some(POLL))?;
    backend.get_mut().set_read_timeout(Some(POLL))?;
    let result = forward(
        &mut terminal,
        &mut backend,
        store,
        events,
        overrides,
        Some(tmux),
    );
    let _ = terminal.close(None);
    let _ = backend.close(None);
    let _ = terminal.get_mut().shutdown(Shutdown::Both);
    let _ = backend.get_mut().shutdown(Shutdown::Both);
    result
}

fn read(websocket: &mut WebSocket<UnixStream>) -> Result<Option<Message>> {
    match websocket.read() {
        Ok(message) => Ok(Some(message)),
        Err(WsError::Io(error))
            if matches!(
                error.kind(),
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(
            WsError::ConnectionClosed
            | WsError::AlreadyClosed
            | WsError::Protocol(tungstenite::error::ProtocolError::ResetWithoutClosingHandshake),
        ) => Ok(Some(Message::Close(None))),
        Err(WsError::Io(error))
            if matches!(
                error.kind(),
                ErrorKind::ConnectionReset
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::NotConnected
            ) =>
        {
            Ok(Some(Message::Close(None)))
        }
        Err(error) => Err(error).context("read Codex WebSocket"),
    }
}

fn forward(
    terminal: &mut WebSocket<UnixStream>,
    backend: &mut WebSocket<UnixStream>,
    store: &Store,
    events: &mut Events,
    overrides: &LaunchOverrides,
    tmux: Option<&Tmux>,
) -> Result<()> {
    loop {
        for _ in 0..64 {
            match read(backend)? {
                Some(Message::Text(text)) => {
                    let message: Value =
                        serde_json::from_str(&text).context("parse Codex server message")?;
                    events.response(store, &message)?;
                    if let Some(tmux) = tmux {
                        if let Err(error) = events.refresh_title(store, tmux) {
                            eprintln!("wips: Codex pane title update failed: {error:#}");
                        }
                    }
                    terminal.send(Message::Text(text))?;
                }
                Some(Message::Binary(data)) => terminal.send(Message::Binary(data))?,
                Some(Message::Close(frame)) => {
                    let _ = terminal.close(frame);
                    return Ok(());
                }
                Some(_) => backend.flush()?,
                None => break,
            }
        }
        match read(terminal)? {
            Some(Message::Text(text)) => {
                let mut message: Value =
                    serde_json::from_str(&text).context("parse Codex terminal message")?;
                let preserve_saved = events.has_selected()
                    && matches!(
                        message["method"].as_str(),
                        Some("thread/resume" | "thread/fork")
                    );
                if !preserve_saved {
                    overrides.apply(&mut message, events.cwd());
                }
                overrides.apply_environment(&mut message);
                events.request(&message)?;
                backend.send(Message::Text(message.to_string().into()))?;
            }
            Some(Message::Binary(data)) => backend.send(Message::Binary(data))?,
            Some(Message::Close(frame)) => {
                let _ = backend.close(frame);
                return Ok(());
            }
            Some(_) => terminal.flush()?,
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::thread;
    use std::time::{Duration, Instant};

    use anyhow::{Result, ensure};
    use serde_json::{Value, json};
    use tungstenite::Message;

    use super::{POLL, connect};
    use crate::codex_events::Events;
    use crate::codex_launch::LaunchOverrides;
    use crate::model::NewSession;
    use crate::store::Store;
    use crate::tmux::Tmux;

    #[test]
    fn terminal_connection_preserves_rpc_approvals_and_records_backend_identity() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("wips.sqlite");
        let store = Store::open(&database)?;
        store.create_or_update_tab("tab", 0, "Example")?;
        store.create_session(&NewSession {
            id: "pane".to_owned(),
            tab_id: "tab".to_owned(),
            position: 0,
            agent: "codex".to_owned(),
            agent_session_id: None,
            cwd: directory.path().to_path_buf(),
            title: "Example".to_owned(),
            provider_ready: false,
        })?;
        let (terminal, relay) = UnixStream::pair()?;
        terminal.set_read_timeout(Some(Duration::from_secs(3)))?;
        let backend_path = directory.path().join("backend.sock");
        let listener = UnixListener::bind(&backend_path)?;
        listener.set_nonblocking(true)?;
        let cwd = directory.path().to_path_buf();
        let worker = thread::spawn(move || -> Result<()> {
            let mut events = Events::new("pane".to_owned(), None, cwd);
            let overrides = LaunchOverrides::parse(&["--model=example-model".to_owned()])?;
            let tmux = Tmux::new("fixture", "fixture", std::env::current_exe()?);
            connect(relay, &backend_path, &store, &mut events, &overrides, &tmux)
        });
        let (mut client, _) = tungstenite::client("ws://127.0.0.1/", terminal)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let backend_input = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    ensure!(
                        Instant::now() < deadline,
                        "relay did not connect to the backend socket"
                    );
                    thread::sleep(POLL);
                }
                Err(error) => return Err(error.into()),
            }
        };
        backend_input.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut backend = tungstenite::accept(backend_input)?;
        let request = json!({"id":1,"method":"thread/start","params":{}});
        client.send(Message::Text(request.to_string().into()))?;
        let request: Value = serde_json::from_str(backend.read()?.into_text()?.as_str())?;
        assert_eq!(request["params"]["model"], "example-model");
        let response = json!({"id":1,"result":{"thread":{"id":"example-thread"}}});
        backend.send(Message::Text(response.to_string().into()))?;
        assert_eq!(client.read()?.into_text()?.as_str(), response.to_string());
        let approval = json!({"id":"approval","method":"item/commandExecution/requestApproval","params":{"threadId":"example-thread"}});
        backend.send(Message::Text(approval.to_string().into()))?;
        assert_eq!(client.read()?.into_text()?.as_str(), approval.to_string());
        let accepted = json!({"id":"approval","result":{"decision":"accept"}});
        client.send(Message::Text(accepted.to_string().into()))?;
        assert_eq!(
            serde_json::from_str::<Value>(backend.read()?.into_text()?.as_str())?,
            accepted
        );
        client.close(None)?;
        worker.join().expect("relay thread should finish")?;
        let store = Store::open(&database)?;
        assert_eq!(
            store
                .get_session("pane")?
                .unwrap()
                .agent_session_id
                .as_deref(),
            Some("example-thread")
        );
        Ok(())
    }
}
