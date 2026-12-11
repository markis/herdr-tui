//! herdr-app's layout document is shown read-only: this test plays herdr-app, starting
//! terminals with hc and writing the `herdr-app` document itself.
//! The core tests need herdr-core and run only with `HERDR_CORE_BACKEND=1`.
#![cfg(unix)]

pub mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(20);
// Matches core_backend's session for isolated cores.
const CORE_SESSION: &str = "t";
const DOC: &str = "herdr-app";

fn core_backend_enabled() -> bool {
    std::env::var("HERDR_CORE_BACKEND").as_deref() == Ok("1")
}

struct Base {
    root: PathBuf,
    config_home: PathBuf,
    runtime_dir: PathBuf,
    socket: PathBuf,
}

impl Base {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        // Core socket paths live under the runtime dir and must stay short.
        let root = PathBuf::from(format!("/tmp/hcm-{}-{nanos:x}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let config_home = root.join("c");
        let runtime_dir = root.join("runtime");
        let data_dir = config_home.join(if cfg!(debug_assertions) {
            "herdr-dev"
        } else {
            "herdr"
        });
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::write(
            data_dir.join("config.toml"),
            "onboarding = false\n[terminal]\ndefault_shell = \"/bin/sh\"\n\
             [core]\nenabled = true\nshare_layout = true\n",
        )
        .unwrap();
        support::register_runtime_dir(&runtime_dir);
        Self {
            socket: runtime_dir.join("herdr.sock"),
            root,
            config_home,
            runtime_dir,
        }
    }

    fn start_server(&self) -> Server {
        let child = Command::new(env!("CARGO_BIN_EXE_herdr"))
            .arg("server")
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("HERDR_SOCKET_PATH", &self.socket)
            .env("HERDR_CORE_STATE_FROM_RUNTIME_DIR", "1")
            .env("SHELL", "/bin/sh")
            .env_remove("HERDR_CLIENT_SOCKET_PATH")
            .env_remove("HERDR_CONFIG_PATH")
            .env_remove("HERDR_STARTUP_CWD")
            .env_remove("HERDR_SESSION")
            .env_remove("HERDR_ENV")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        support::register_spawned_herdr_pid(Some(child.id()));
        support::wait_for_socket(&self.socket, WAIT);
        Server { child }
    }

    /// The whole API response, errors included.
    fn api_response(&self, method: &str, params: Value) -> Value {
        let mut stream = UnixStream::connect(&self.socket).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id": "t", "method": method, "params": params})
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn api(&self, method: &str, params: Value) -> Value {
        let response = self.api_response(method, params);
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    fn core_command(&self) -> Command {
        let bin = std::env::var_os("HERDR_CORE_BIN").unwrap_or_else(|| "hc".into());
        let mut command = Command::new(bin);
        command
            .env("HC_SESSION", CORE_SESSION)
            .env("XDG_STATE_HOME", self.runtime_dir.join("hc-state"))
            .env("XDG_RUNTIME_DIR", &self.runtime_dir);
        command
    }

    /// One JSON-RPC call to this test's isolated core through `hc connect`, as herdr-app makes.
    fn core(&self, method: &str, params: Value) -> Value {
        let mut child = self
            .core_command()
            .args(["connect", "--session", CORE_SESSION])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let _ = child.kill();
        let output = child.wait_with_output().unwrap();
        let response: Value = serde_json::from_str(&line).unwrap_or_else(|err| {
            panic!(
                "{method}: {err}: {line:?} {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    /// Starts a kept shell the way herdr-app does, before any layout names it.
    fn run_terminal(&self) -> String {
        let terminal = self.core(
            "terminal.run",
            json!({"argv": ["/bin/sh"], "cwd": self.root.display().to_string(),
                   "size": {"cols": 80, "rows": 24}, "keep": true, "no_parent": true,
                   "no_notify": true}),
        );
        terminal["address"].as_str().unwrap().to_owned()
    }

    fn doc_version(&self) -> u64 {
        self.core("doc.get", json!({"name": DOC}))["version"]
            .as_u64()
            .unwrap()
    }

    fn write_layout(&self, value: Value) -> u64 {
        let version = self.doc_version();
        self.core(
            "doc.set",
            json!({"name": DOC, "value": value, "version": version}),
        )["version"]
            .as_u64()
            .unwrap()
    }

    fn terminal_text(&self, address: &str) -> String {
        self.core("terminal.read", json!({"terminal": address, "lines": 200}))["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    fn terminal_live(&self, address: &str) -> bool {
        self.core("terminal.list", json!({"all": true}))["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|terminal| {
                terminal["address"].as_str() == Some(address)
                    && terminal["state"].as_str() != Some("finished")
            })
    }

    fn mirrored_workspace(&self, label: &str) -> Option<Value> {
        self.api("workspace.list", json!({}))["workspaces"]
            .as_array()?
            .iter()
            .find(|ws| ws["label"].as_str() == Some(label) && ws["mirrored"] == json!(true))
            .cloned()
    }

    fn mirrored_panes(&self) -> Vec<Value> {
        self.api("pane.list", json!({}))["panes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|pane| pane["mirrored"] == json!(true))
            .cloned()
            .collect()
    }

    fn pane_labelled(&self, label: &str) -> Option<String> {
        self.mirrored_panes()
            .into_iter()
            .find(|pane| pane["label"].as_str() == Some(label))
            .and_then(|pane| pane["pane_id"].as_str().map(str::to_owned))
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        let _ = self
            .core_command()
            .args(["server", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        support::cleanup_test_base(&self.root);
    }
}

struct Server {
    child: Child,
}

impl Server {
    fn wait_for_exit(&mut self) {
        let deadline = Instant::now() + WAIT;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "server did not stop");
            std::thread::sleep(Duration::from_millis(25));
        }
        support::unregister_spawned_herdr_pid(Some(self.child.id()));
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let pid = self.child.id();
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            let _ = self.child.wait();
            support::unregister_spawned_herdr_pid(Some(pid));
        }
    }
}

fn wait_for<T>(mut probe: impl FnMut() -> Option<T>, what: &str) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One space, one tab: two terminals side by side, the second over a mod block.
fn layout(space: &str, tab: &str, first: (&str, &str), second: &str) -> Value {
    let (first_address, first_title) = first;
    json!({"spaces": [{
        "id": "s-test", "name": space, "folder": "/tmp", "color": "teal",
        "tabs": [{"id": "tb-test", "name": tab, "root": {"id": "tb-test", "type": "row", "children": [
            {"id": "p-one", "type": "block", "content": {"terminal": first_address},
             "title": first_title, "size": {"weight": 0.6}},
            {"id": "c-test", "type": "column", "size": {"weight": 0.4}, "children": [
                {"id": "p-two", "type": "block", "content": {"terminal": second}, "title": "second"},
                {"id": "p-files", "type": "block", "content": {"mod": "files", "props": {}}}
            ]}
        ]}}]
    }]})
}

fn error_code(response: &Value) -> Option<&str> {
    response["error"]["code"].as_str()
}

#[test]
fn herdr_app_layout_is_mirrored_read_only_and_survives_server_stop() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let mut server = base.start_server();
    let one = base.run_terminal();
    let two = base.run_terminal();
    base.write_layout(layout("app-space", "main", (&one, "first"), &two));

    let workspace = wait_for(
        || base.mirrored_workspace("app-space"),
        "the mirrored space",
    );
    let workspace_id = workspace["workspace_id"].as_str().unwrap().to_owned();
    let tabs = base.api("tab.list", json!({"workspace_id": workspace_id}))["tabs"].clone();
    assert_eq!(tabs.as_array().unwrap().len(), 1, "{tabs}");
    assert_eq!(tabs[0]["label"], "main");
    let panes = wait_for(
        || {
            let panes = base.mirrored_panes();
            (panes.len() == 3).then_some(panes)
        },
        "three mirrored panes",
    );
    let placeholder = panes
        .iter()
        .find(|pane| pane["restore_error"].as_str().is_some())
        .expect("the mod block is a placeholder");
    assert!(
        placeholder["restore_error"]
            .as_str()
            .unwrap()
            .contains("herdr-app mod \"files\""),
        "{placeholder}"
    );

    // Typing in the TUI reaches herdr-app's terminal, and its output comes back.
    let first = wait_for(
        || base.pane_labelled("first"),
        "the first pane by its title",
    );
    base.api(
        "pane.send_text",
        json!({"pane_id": first, "text": "echo typed-$((40+2))\r"}),
    );
    wait_for(
        || base.terminal_text(&one).contains("typed-42").then_some(()),
        "typed text in the core terminal",
    );
    wait_for(
        || {
            let read = base.api(
                "pane.read",
                json!({"pane_id": first, "source": "recent", "lines": 50}),
            );
            read.to_string().contains("typed-42").then_some(())
        },
        "the terminal's output in the pane",
    );

    // A changed document is reflected live.
    let version = base.write_layout(layout("renamed-space", "logs", (&one, "renamed"), &two));
    wait_for(
        || base.mirrored_workspace("renamed-space"),
        "the renamed space",
    );
    wait_for(|| base.pane_labelled("renamed"), "the renamed pane");
    let tabs = base.api("tab.list", json!({"workspace_id": workspace_id}))["tabs"].clone();
    assert_eq!(tabs[0]["label"], "logs");

    // Structural changes are refused and never reach the document.
    let first = base.pane_labelled("renamed").unwrap();
    let refused = [
        base.api_response(
            "pane.split",
            json!({"target_pane_id": first, "direction": "right"}),
        ),
        base.api_response("pane.close", json!({"pane_id": first})),
        base.api_response("tab.create", json!({"workspace_id": workspace_id})),
        base.api_response("workspace.close", json!({"workspace_id": workspace_id})),
        base.api_response(
            "workspace.rename",
            json!({"workspace_id": workspace_id, "label": "nope"}),
        ),
    ];
    for response in &refused {
        assert_eq!(error_code(response), Some("mirrored_layout"), "{response}");
    }
    assert_eq!(base.mirrored_panes().len(), 3);
    assert_eq!(
        base.doc_version(),
        version,
        "a refused change writes nothing"
    );

    // A stopping server detaches: herdr-app's terminals and document stay as they were.
    base.api("server.stop", json!({}));
    server.wait_for_exit();
    assert!(base.terminal_live(&one), "{one} survives server stop");
    assert!(base.terminal_live(&two), "{two} survives server stop");
    assert_eq!(base.doc_version(), version);
    assert!(base.terminal_text(&one).contains("typed-42"));
}

#[test]
fn a_space_removed_from_the_document_detaches_its_terminals() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let _server = base.start_server();
    let one = base.run_terminal();
    let two = base.run_terminal();
    base.write_layout(layout("gone-space", "main", (&one, "first"), &two));
    wait_for(
        || base.mirrored_workspace("gone-space"),
        "the mirrored space",
    );

    base.write_layout(json!({"spaces": []}));
    wait_for(
        || base.mirrored_panes().is_empty().then_some(()),
        "the space to leave",
    );
    assert!(base.terminal_live(&one));
    assert!(base.terminal_live(&two));
    base.api("server.stop", json!({}));
}

/// The mirror only reads: no production source calls the core's document write method.
#[test]
fn production_code_never_writes_a_core_document() {
    fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    assert!(found.len() > 100, "found {} sources", found.len());
    let method = ["doc", "set"].join(".");
    let writers = found
        .iter()
        .filter(|path| fs::read_to_string(path).unwrap().contains(&method))
        .collect::<Vec<_>>();
    assert!(writers.is_empty(), "{method} appears in {writers:?}");
}
