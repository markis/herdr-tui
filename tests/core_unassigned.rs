//! Live terminals that no block of herdr-app's layout shows are listed and can be placed.
//! These tests play herdr-app and `hc` against an isolated core, and run only with
//! `HERDR_CORE_BACKEND=1`.
#![cfg(unix)]

pub mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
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
    client_socket: PathBuf,
}

impl Base {
    fn new(share_layout: bool) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        // Core socket paths live under the runtime dir and must stay short.
        let root = PathBuf::from(format!("/tmp/hcu-{}-{nanos:x}", std::process::id()));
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
            format!(
                "onboarding = false\n[terminal]\ndefault_shell = \"/bin/sh\"\n\
                 [core]\nenabled = true\nshare_layout = {share_layout}\n"
            ),
        )
        .unwrap();
        support::register_runtime_dir(&runtime_dir);
        Self {
            socket: runtime_dir.join("herdr.sock"),
            client_socket: runtime_dir.join("herdr-client.sock"),
            root,
            config_home,
            runtime_dir,
        }
    }

    fn herdr(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr"));
        command
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("HERDR_SOCKET_PATH", &self.socket)
            .env("HERDR_CLIENT_SOCKET_PATH", &self.client_socket)
            .env("HERDR_CORE_STATE_FROM_RUNTIME_DIR", "1")
            .env("SHELL", "/bin/sh")
            .env_remove("HERDR_CONFIG_PATH")
            .env_remove("HERDR_STARTUP_CWD")
            .env_remove("HERDR_SESSION")
            .env_remove("HERDR_ENV");
        command
    }

    fn start_server(&self) -> Server {
        let child = self
            .herdr()
            .arg("server")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        support::register_spawned_herdr_pid(Some(child.id()));
        support::wait_for_socket(&self.socket, WAIT);
        Server { child }
    }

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

    /// One JSON-RPC call to this test's isolated core through `hc connect`, as herdr-app makes.
    fn core(&self, method: &str, params: Value) -> Value {
        let bin = std::env::var_os("HERDR_CORE_BIN").unwrap_or_else(|| "hc".into());
        let mut child = Command::new(bin)
            .env("HC_SESSION", CORE_SESSION)
            .env("XDG_STATE_HOME", self.runtime_dir.join("hc-state"))
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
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

    /// Starts a terminal the way `hc run` does: no herdr label, no layout.
    fn hc_run(&self, script: &str, labels: Value) -> (String, u64) {
        let terminal = self.core(
            "terminal.run",
            json!({"argv": ["/bin/sh", "-c", script], "cwd": self.root.display().to_string(),
                   "size": {"cols": 80, "rows": 24}, "no_parent": true, "no_notify": true,
                   "labels": labels}),
        );
        (
            terminal["address"].as_str().unwrap().to_owned(),
            terminal["pid"].as_u64().unwrap(),
        )
    }

    fn doc(&self) -> (Value, u64) {
        let doc = self.core("doc.get", json!({"name": DOC}));
        (doc["value"].clone(), doc["version"].as_u64().unwrap())
    }

    fn write_layout(&self, value: Value) -> u64 {
        let (_, version) = self.doc();
        self.core(
            "doc.set",
            json!({"name": DOC, "value": value, "version": version}),
        )["version"]
            .as_u64()
            .unwrap()
    }

    fn terminal(&self, address: &str) -> Value {
        self.core("terminal.list", json!({"all": true}))["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|terminal| terminal["address"].as_str() == Some(address))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn unplaced(&self) -> Vec<String> {
        self.api("terminal.unplaced.list", json!({}))["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|terminal| terminal["address"].as_str().map(str::to_owned))
            .collect()
    }

    fn pane_text(&self, pane_id: &str) -> String {
        self.api(
            "pane.read",
            json!({"pane_id": pane_id, "source": "recent", "lines": 100}),
        )
        .to_string()
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        let bin = std::env::var_os("HERDR_CORE_BIN").unwrap_or_else(|| "hc".into());
        let _ = Command::new(bin)
            .env("HC_SESSION", CORE_SESSION)
            .env("XDG_STATE_HOME", self.runtime_dir.join("hc-state"))
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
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

/// One space with one tab showing `address`, as herdr-app writes it.
fn layout(address: &str) -> Value {
    json!({"spaces": [{"id": "s-test", "name": "app", "folder": "/tmp", "color": "teal",
        "tabs": [{"id": "tb-test", "name": "main", "root": {"id": "tb-test", "type": "row",
            "children": [{"id": "p-one", "type": "block", "content": {"terminal": address},
                          "future_node_key": 1}]}}]}],
        "future_top_level": {"kept": true}})
}

fn blocks(doc: &Value) -> Vec<Value> {
    fn walk(node: &Value, out: &mut Vec<Value>) {
        if node["type"] == "block" {
            out.push(node.clone());
        }
        for child in node["children"].as_array().into_iter().flatten() {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    for space in doc["spaces"].as_array().into_iter().flatten() {
        for tab in space["tabs"].as_array().into_iter().flatten() {
            walk(&tab["root"], &mut out);
        }
    }
    out
}

#[test]
fn a_terminal_started_with_hc_is_listed_then_placed_with_its_program_and_output() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new(true);
    let _server = base.start_server();
    let (shown, _) = base.hc_run("exec /bin/sh", json!({}));
    base.write_layout(layout(&shown));
    let (address, pid) = base.hc_run("echo before-placing; exec /bin/sh", json!({}));

    wait_for(
        || base.unplaced().contains(&address).then_some(()),
        "the hc terminal in the unplaced list",
    );
    assert!(
        !base.unplaced().contains(&shown),
        "a terminal in the layout is not unplaced"
    );
    let listed = base.api("terminal.unplaced.list", json!({}))["terminals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|terminal| terminal["address"] == address.as_str())
        .cloned()
        .unwrap();
    assert_eq!(listed["pid"].as_u64(), Some(pid), "{listed}");
    assert_eq!(listed["cwd"].as_str(), Some(base.root.to_str().unwrap()));

    // The CLI shows the same list.
    let output = base
        .herdr()
        .args(["terminal", "unplaced"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with(&format!("{address}\t"))),
        "{stdout}"
    );

    let (_, version) = base.doc();
    let output = base
        .herdr()
        .args(["terminal", "place", &address, "--focus"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let placed: Value = serde_json::from_slice(&output.stdout).unwrap();
    let pane_id = placed["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (doc, after) = base.doc();
    assert_eq!(after, version + 1, "one write");
    let addresses: Vec<_> = blocks(&doc)
        .iter()
        .map(|block| block["content"]["terminal"].clone())
        .collect();
    assert_eq!(addresses, [json!(shown), json!(address)], "{doc}");
    assert_eq!(doc["future_top_level"], json!({"kept": true}));
    assert_eq!(blocks(&doc)[0]["future_node_key"], 1);
    let labels = base.terminal(&address)["labels"].clone();
    assert_eq!(labels["herdr.space"], "s-test", "{labels}");
    assert_eq!(labels["herdr.tab"], "tb-test", "{labels}");

    // Same program, earlier output shown, input reaches it.
    assert_eq!(base.terminal(&address)["pid"].as_u64(), Some(pid));
    wait_for(
        || {
            base.pane_text(&pane_id)
                .contains("before-placing")
                .then_some(())
        },
        "the terminal's earlier output in the new pane",
    );
    base.api(
        "pane.send_text",
        json!({"pane_id": pane_id, "text": "echo typed-$((40+2))\r"}),
    );
    wait_for(
        || base.pane_text(&pane_id).contains("typed-42").then_some(()),
        "typed input echoed in the placed pane",
    );
    assert_eq!(base.terminal(&address)["pid"].as_u64(), Some(pid));
    let focused = base.api("pane.current", json!({}));
    assert!(focused.to_string().contains(&pane_id), "{focused}");
    wait_for(
        || (!base.unplaced().contains(&address)).then_some(()),
        "the placed terminal to leave the list",
    );
}

#[test]
fn a_client_learns_the_list_from_an_optional_endpoint_control() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new(true);
    let _server = base.start_server();
    let (shown, _) = base.hc_run("exec /bin/sh", json!({}));
    base.write_layout(layout(&shown));
    support::wait_for_socket(&base.client_socket, WAIT);
    let mut stream = UnixStream::connect(&base.client_socket).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let (_, error) = support::client_shell_handshake(
        &mut stream,
        support::CURRENT_ENDPOINT_PROTOCOL_GENERATION,
        80,
        24,
    )
    .unwrap();
    assert!(error.is_none(), "{error:?}");
    let (address, _) = base.hc_run("exec /bin/sh", json!({}));
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(
            Instant::now() < deadline,
            "no unplaced-terminal control arrived"
        );
        let (variant, payload) = support::read_server_message(&mut stream).unwrap();
        if variant != support::SERVER_MESSAGE_ENDPOINT_CONTROL {
            continue;
        }
        let Some((kind, data)) = support::decode_endpoint_control_payload(&payload) else {
            continue;
        };
        if kind != "endpoint.unplaced-terminals.v1" {
            continue;
        }
        let projection: Value = serde_json::from_str(&data).unwrap();
        let addresses: Vec<_> = projection["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|terminal| terminal["address"].clone())
            .collect();
        if addresses.contains(&json!(address)) {
            assert!(!addresses.contains(&json!(shown)));
            break;
        }
    }
}

#[test]
fn a_terminal_herdr_app_places_leaves_the_list_and_claimed_ones_wait_or_stay_out() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new(true);
    let _server = base.start_server();
    let (shown, _) = base.hc_run("exec /bin/sh", json!({}));
    base.write_layout(layout(&shown));
    let (plain, _) = base.hc_run("exec /bin/sh", json!({}));
    let (claimed, _) = base.hc_run(
        "exec /bin/sh",
        json!({"herdr.space": "s-elsewhere", "herdr.tab": "tb-elsewhere"}),
    );
    let started = Instant::now();
    let (foreign, _) = base.hc_run("exec /bin/sh", json!({"herdr.session": "/another/herdr"}));

    wait_for(
        || base.unplaced().contains(&plain).then_some(()),
        "the plain terminal in the list",
    );
    if started.elapsed() < Duration::from_secs(2) {
        assert!(
            !base.unplaced().contains(&claimed),
            "a terminal labelled for a herdr-app space waits first"
        );
    }
    let deadline = Instant::now() + WAIT;
    while !base.unplaced().contains(&claimed) {
        if Instant::now() > deadline {
            panic!(
                "{claimed} never listed after its grace period: record {}, list {:?}",
                base.terminal(&claimed),
                base.unplaced()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert!(
        !base.unplaced().contains(&foreign),
        "another herdr session's terminal"
    );

    // herdr-app places one itself: it leaves the list.
    let mut doc = layout(&shown);
    doc["spaces"][0]["tabs"][0]["root"]["children"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "p-two", "type": "block", "content": {"terminal": plain}}));
    base.write_layout(doc);
    wait_for(
        || (!base.unplaced().contains(&plain)).then_some(()),
        "the terminal herdr-app placed to leave the list",
    );
    // An ended terminal leaves it too.
    base.core("terminal.kill", json!({"terminal": claimed}));
    wait_for(
        || (!base.unplaced().contains(&claimed)).then_some(()),
        "the ended terminal to leave the list",
    );
}

#[test]
fn with_sharing_off_the_list_is_empty_and_placing_is_refused() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new(false);
    let _server = base.start_server();
    let (address, _) = base.hc_run("exec /bin/sh", json!({}));
    std::thread::sleep(Duration::from_millis(500));
    assert!(base.unplaced().is_empty());
    let response = base.api_response("terminal.place", json!({"address": address}));
    assert_eq!(response["error"]["code"], "layout_not_shared", "{response}");
    assert!(base.terminal(&address)["labels"]
        .get("herdr.space")
        .is_none());
}
