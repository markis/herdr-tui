//! Remote layout sharing with two isolated cores on one machine. Core A plays the local machine;
//! core B plays a remote named `box`, joined to A through a fake `ssh` given to A as `HC_SSH`
//! (as in tests/core_machines.rs). A herdr server runs "on box": B's HOME and XDG dirs, core
//! required, sharing on, core session `rs`, the environment the SSH bridge gives it. The tests play
//! herdr-app through A with `on: box` and check both sides. Runs only with `HERDR_CORE_BACKEND=1`.
#![cfg(unix)]

pub mod support;
#[path = "support/terminal_screen.rs"]
mod terminal_screen;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(30);
// Matches core_backend's session for isolated cores.
const LOCAL_CORE_SESSION: &str = "t";
const MACHINE: &str = "box";
const REMOTE_SESSION: &str = "rs";
const DOC: &str = "herdr-app";

fn core_backend_enabled() -> bool {
    std::env::var("HERDR_CORE_BACKEND").as_deref() == Ok("1")
}

fn app_dir() -> &'static str {
    if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    }
}

fn hc_bin() -> PathBuf {
    let bin = std::env::var_os("HERDR_CORE_BIN")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|dir| dir.join("hc"))
                .find(|candidate| candidate.is_file())
        })
        .expect("hc is needed for the core backend tests");
    fs::canonicalize(bin).expect("hc resolves")
}

fn write_script(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn wait_for<T>(mut probe: impl FnMut() -> Option<T>, what: &str) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Two cores, `box` added to A, and B's herdr server when one runs.
struct Pair {
    root: PathBuf,
    remote: PathBuf,
    hc: PathBuf,
    server: Option<Child>,
}

impl Pair {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        // Core and herdr socket paths live under these dirs and must stay short.
        let root = PathBuf::from(format!("/tmp/hrl-{}-{nanos:x}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let remote = root.join("b");
        for dir in [
            root.join("runtime"),
            root.join("hcbin"),
            remote.join("run"),
            remote.join("hc-state"),
            remote.join("config").join(app_dir()),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(
            remote.join("config").join(app_dir()).join("config.toml"),
            "onboarding = false\n[terminal]\ndefault_shell = \"/bin/sh\"\n",
        )
        .unwrap();
        let hc = hc_bin();
        // The core line and the remote herdr server both find `herdr-core` on box's PATH.
        std::os::unix::fs::symlink(&hc, root.join("hcbin/herdr-core")).unwrap();
        write_script(
            &root.join("core-ssh"),
            &format!(
                "#!/bin/sh\ntarget=$1; shift\ncase \"$target\" in\n  {MACHINE}) exec env -i {env} sh -c \"$*\" ;;\n  \
                 *) echo \"ssh: Could not resolve hostname $target\" >&2; exit 255 ;;\nesac\n",
                env = remote_env_words(&remote, &root.join("hcbin").display().to_string()),
            ),
        );
        support::register_runtime_dir(&root.join("runtime"));
        support::register_runtime_dir(&remote.join("run"));
        let pair = Self {
            root,
            remote,
            hc,
            server: None,
        };
        pair.add_machine();
        pair
    }

    fn local_hc(&self) -> Command {
        let mut command = Command::new(&self.hc);
        command
            .env("HC_SESSION", LOCAL_CORE_SESSION)
            .env("XDG_STATE_HOME", self.root.join("runtime/hc-state"))
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            .env("HC_SSH", self.root.join("core-ssh"))
            .stdin(Stdio::null());
        command
    }

    fn add_machine(&self) {
        let output = self
            .local_hc()
            .args([
                "--json",
                "machine",
                "add",
                MACHINE,
                "--name",
                MACHINE,
                "--session",
                REMOTE_SESSION,
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "hc machine add: {}", text(&output));
        wait_for(
            || {
                let machines = self.core("machine.list", json!({}));
                (machines["machines"][0]["state"] == "connected").then_some(())
            },
            "box to connect",
        );
    }

    /// One JSON-RPC call to core A through `hc connect`, as herdr-app makes.
    fn core_response(&self, method: &str, params: Value) -> Value {
        let mut child = self
            .local_hc()
            .args(["connect", "--session", LOCAL_CORE_SESSION])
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
        serde_json::from_str(&line).unwrap_or_else(|err| {
            panic!(
                "{method}: {err}: {line:?} {}",
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }

    fn core(&self, method: &str, params: Value) -> Value {
        let response = self.core_response(method, params);
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    /// box's layout document, read through A.
    fn remote_doc(&self) -> (Value, u64) {
        let doc = self.core("doc.get", json!({"name": DOC, "on": MACHINE}));
        (doc["value"].clone(), doc["version"].as_u64().unwrap())
    }

    /// Writes box's document through A at its current version.
    fn write_remote_doc(&self, value: Value) -> u64 {
        let (_, version) = self.remote_doc();
        self.core(
            "doc.set",
            json!({"name": DOC, "on": MACHINE, "value": value, "version": version}),
        )["version"]
            .as_u64()
            .unwrap()
    }

    /// box's terminals as A lists them, by `box/tN` address.
    fn remote_terminals(&self) -> BTreeMap<String, Value> {
        self.core("terminal.list", json!({"on": MACHINE, "all": true}))["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|terminal| {
                Some((terminal["address"].as_str()?.to_owned(), terminal.clone()))
            })
            .collect()
    }

    fn live_pid(&self, address: &str) -> Option<u64> {
        let terminals = self.remote_terminals();
        let terminal = terminals.get(address)?;
        (terminal["state"] == "live")
            .then(|| terminal["pid"].as_u64())
            .flatten()
    }

    /// A kept shell on box, started through A the way herdr-app starts one.
    fn run_remote_terminal(&self) -> String {
        let terminal = self.core(
            "terminal.run",
            json!({"argv": ["/bin/sh"], "on": MACHINE, "cwd": "/tmp",
                   "size": {"cols": 80, "rows": 24}, "keep": true, "no_parent": true,
                   "no_notify": true}),
        );
        terminal["address"].as_str().unwrap().to_owned()
    }

    fn read_through_local(&self, address: &str) -> String {
        self.core("terminal.read", json!({"terminal": address, "lines": 200}))["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    fn remote_session_dir(&self) -> PathBuf {
        self.remote
            .join("config")
            .join(app_dir())
            .join("sessions")
            .join(REMOTE_SESSION)
    }

    fn remote_socket(&self) -> PathBuf {
        self.remote_session_dir().join("herdr.sock")
    }

    /// Binds after the server has chosen its backend and sharing; the bridge waits for it too.
    fn remote_client_socket(&self) -> PathBuf {
        self.remote_session_dir().join("herdr-client.sock")
    }

    /// herdr as run on box by the bridge: B's environment plus the bridge's requirements.
    fn remote_herdr(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr"));
        command.env_clear();
        for (key, value) in remote_env(&self.remote, &self.root.join("hcbin")) {
            command.env(key, value);
        }
        command
            .env("SHELL", "/bin/sh")
            .env("HERDR_CORE_BACKEND", "1")
            .env("HERDR_CORE_REQUIRED", "1")
            .env("HERDR_SHARE_LAYOUT", "1")
            .env("HERDR_CORE_SESSION", REMOTE_SESSION)
            .env("HERDR_MACHINE_SYNC", "0")
            .env("HERDR_DISABLE_SOUND", "1")
            .args(["--session", REMOTE_SESSION])
            .args(args)
            .stdin(Stdio::null());
        command
    }

    fn start_remote_server(&mut self, extra_env: &[(&str, &str)]) {
        let child = self
            .remote_herdr(&["server"])
            .envs(extra_env.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        support::register_spawned_herdr_pid(Some(child.id()));
        support::wait_for_socket(&self.remote_client_socket(), WAIT);
        self.server = Some(child);
    }

    /// `herdr server detach` or `stop` on box, then waits for the server to exit.
    fn end_remote_server(&mut self, how: &str) {
        let output = self.remote_herdr(&["server", how]).output().unwrap();
        assert!(output.status.success(), "server {how}: {}", text(&output));
        if let Some(mut child) = self.server.take() {
            let deadline = Instant::now() + WAIT;
            while child.try_wait().unwrap().is_none() {
                assert!(Instant::now() < deadline, "remote server did not exit");
                std::thread::sleep(Duration::from_millis(25));
            }
            support::unregister_spawned_herdr_pid(Some(child.id()));
        }
        wait_for(
            || {
                UnixStream::connect(self.remote_socket())
                    .is_err()
                    .then_some(())
            },
            "the remote server socket to close",
        );
    }

    fn remote_api_response(&self, method: &str, params: Value) -> Value {
        let mut stream = UnixStream::connect(self.remote_socket()).unwrap();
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

    fn remote_api(&self, method: &str, params: Value) -> Value {
        let response = self.remote_api_response(method, params);
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    fn remote_panes(&self) -> Vec<Value> {
        self.remote_api("pane.list", json!({}))["panes"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn remote_workspace(&self, label: &str) -> Option<Value> {
        self.remote_api("workspace.list", json!({}))["workspaces"]
            .as_array()?
            .iter()
            .find(|ws| ws["label"].as_str() == Some(label))
            .cloned()
    }

    fn type_into_remote_pane(&self, pane_id: &str, command: &str) {
        let response = self.remote_api(
            "pane.send_input",
            json!({"pane_id": pane_id, "text": command, "keys": ["Enter"]}),
        );
        assert_eq!(response["type"], "ok", "{response}");
    }

    /// The remote server makes a workspace and splits its pane; returns the two pane ids.
    fn remote_workspace_with_split(&self, label: &str) -> (String, String) {
        let created = self.remote_api(
            "workspace.create",
            json!({"cwd": "/tmp", "focus": true, "label": label}),
        );
        let first = created["root_pane"]["pane_id"].as_str().unwrap().to_owned();
        let split = self.remote_api(
            "pane.split",
            json!({"target_pane_id": first, "direction": "right"}),
        );
        let second = split["pane"]["pane_id"].as_str().unwrap().to_owned();
        (first, second)
    }

    fn stop_remote_core(&self) {
        let _ = Command::new(&self.hc)
            .args(["server", "stop"])
            .env_clear()
            .envs(remote_env(&self.remote, Path::new("/nonexistent")))
            .env("HC_SESSION", REMOTE_SESSION)
            .output();
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        // Ends a remote server whether this test or the bridge started it.
        let _ = self
            .remote_herdr(&["server", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(mut child) = self.server.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
            support::unregister_spawned_herdr_pid(Some(child.id()));
        }
        let _ = self
            .local_hc()
            .args(["server", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        self.stop_remote_core();
        support::unregister_runtime_dir(&self.remote.join("run"));
        support::cleanup_test_base(&self.root);
    }
}

/// box's login environment: its own HOME and XDG dirs, `herdr-core` on PATH.
fn remote_env(remote: &Path, hcbin: &Path) -> Vec<(&'static str, String)> {
    vec![
        ("HOME", remote.display().to_string()),
        ("PATH", format!("{}:/usr/bin:/bin", hcbin.display())),
        ("XDG_RUNTIME_DIR", remote.join("run").display().to_string()),
        (
            "XDG_STATE_HOME",
            remote.join("hc-state").display().to_string(),
        ),
        (
            "XDG_CONFIG_HOME",
            remote.join("config").display().to_string(),
        ),
    ]
}

fn remote_env_words(remote: &Path, hcbin: &str) -> String {
    remote_env(remote, Path::new(hcbin))
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn blocks(node: &Value, out: &mut Vec<Value>) {
    if node["type"] == "block" {
        out.push(node.clone());
    }
    for child in node["children"].as_array().into_iter().flatten() {
        blocks(child, out);
    }
}

fn space_named<'a>(doc: &'a Value, name: &str) -> Option<&'a Value> {
    doc["spaces"]
        .as_array()?
        .iter()
        .find(|space| space["name"].as_str() == Some(name))
}

/// The terminal addresses of a space's first tab, as box sees them (`tN`).
fn space_addresses(doc: &Value, name: &str) -> Vec<String> {
    let Some(space) = space_named(doc, name) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    blocks(&space["tabs"][0]["root"], &mut out);
    out.iter()
        .filter_map(|block| block["content"]["terminal"].as_str().map(str::to_owned))
        .collect()
}

fn on_machine(address: &str) -> String {
    format!("{MACHINE}/{address}")
}

fn local_address(address: &str) -> &str {
    address
        .strip_prefix(&format!("{MACHINE}/"))
        .unwrap_or(address)
}

/// One space, one tab, two blocks, written with box's own addresses as herdr-app writes them.
fn app_layout(space: &str, first: (&str, &str), second: &str) -> Value {
    let (first_address, first_title) = first;
    json!({"spaces": [{
        "id": "s-app", "name": space, "folder": "/tmp", "color": "teal",
        "tabs": [{"id": "tb-app", "name": "main", "root": {"id": "tb-app", "type": "row", "children": [
            {"id": "p-one", "type": "block", "content": {"terminal": first_address},
             "title": first_title, "size": {"weight": 0.5}},
            {"id": "p-two", "type": "block", "content": {"terminal": second},
             "title": "second", "size": {"weight": 0.5}}
        ]}}]
    }]})
}

fn by_id<'a>(node: &'a Value, id: &str) -> Option<&'a Value> {
    if node["id"].as_str() == Some(id) {
        return Some(node);
    }
    node["children"]
        .as_array()?
        .iter()
        .find_map(|child| by_id(child, id))
}

/// Waits for a two-block space made on box, and returns its addresses as A addresses them.
fn wait_for_remote_space(pair: &Pair, name: &str, count: usize) -> Vec<String> {
    wait_for(
        || {
            let (doc, _) = pair.remote_doc();
            let addresses = space_addresses(&doc, name);
            (addresses.len() == count).then(|| addresses.iter().map(|a| on_machine(a)).collect())
        },
        "the remote space in box's document",
    )
}

#[test]
fn a_layout_made_by_the_remote_server_is_read_and_driven_through_the_local_core() {
    if !core_backend_enabled() {
        return;
    }
    let mut pair = Pair::new();
    pair.start_remote_server(&[]);
    let status = pair
        .remote_herdr(&["status", "server", "--json"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["backend"]["kind"], "core", "{status}");
    assert_eq!(
        status["backend"]["core_session"], REMOTE_SESSION,
        "{status}"
    );
    assert_eq!(status["capabilities"]["shared_layout"], true, "{status}");

    let (first, second) = pair.remote_workspace_with_split("fwd");
    let addresses = wait_for_remote_space(&pair, "fwd", 2);
    let (doc, _) = pair.remote_doc();
    let space = space_named(&doc, "fwd").unwrap();
    assert_eq!(space["tabs"].as_array().unwrap().len(), 1, "{doc:#}");
    assert_eq!(space["tabs"][0]["root"]["type"], "row", "{doc:#}");
    assert_ne!(addresses[0], addresses[1]);
    for address in &addresses {
        assert!(
            pair.live_pid(address).is_some(),
            "{address} is a live terminal seen from A"
        );
    }

    // Each block's terminal is the pane: what the remote server types shows up through A.
    let panes = pair.remote_panes();
    for (pane, marker) in [(&first, "FWD_ONE"), (&second, "FWD_TWO")] {
        let terminal_id = panes
            .iter()
            .find(|candidate| candidate["pane_id"].as_str() == Some(pane))
            .unwrap()["terminal_id"]
            .clone();
        assert!(terminal_id.is_string());
        pair.type_into_remote_pane(pane, &format!("printf '%s_%s\\n' {marker} SEEN"));
    }
    for (address, marker) in addresses.iter().zip(["FWD_ONE_SEEN", "FWD_TWO_SEEN"]) {
        wait_for(
            || {
                pair.read_through_local(address)
                    .contains(marker)
                    .then_some(())
            },
            "pane output read through A",
        );
    }
    // And input sent through A reaches the remote server's pane.
    pair.core(
        "terminal.send",
        json!({"terminal": addresses[0], "text": "printf 'FROM_%s\\n' LOCAL_CORE"}),
    );
    wait_for(
        || {
            let read = pair.remote_api(
                "pane.read",
                json!({"pane_id": first, "source": "recent", "lines": 50}),
            );
            read["read"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("FROM_LOCAL_CORE"))
                .then_some(())
        },
        "input from A in the remote pane",
    );
}

#[test]
fn a_space_written_through_the_local_core_appears_on_the_remote_server() {
    if !core_backend_enabled() {
        return;
    }
    let mut pair = Pair::new();
    pair.start_remote_server(&[]);
    let one = pair.run_remote_terminal();
    let two = pair.run_remote_terminal();
    assert!(one.starts_with("box/"), "{one}");
    pair.write_remote_doc(app_layout(
        "from-app",
        (local_address(&one), "first"),
        local_address(&two),
    ));

    let workspace = wait_for(
        || pair.remote_workspace("from-app"),
        "the space on the remote server",
    );
    assert_eq!(workspace["mirrored"], true, "{workspace}");
    let pane = wait_for(
        || {
            pair.remote_panes()
                .into_iter()
                .find(|pane| pane["label"].as_str() == Some("first"))
        },
        "the titled pane on the remote server",
    );
    let pane_id = pane["pane_id"].as_str().unwrap().to_owned();
    assert_eq!(
        pair.remote_panes()
            .iter()
            .filter(|pane| pane["workspace_id"] == workspace["workspace_id"])
            .count(),
        2
    );

    // The pane is the terminal A started: input through the remote server lands in it.
    wait_for(
        || {
            pair.type_into_remote_pane(&pane_id, "printf 'REV_%s\\n' TYPED");
            std::thread::sleep(Duration::from_millis(300));
            pair.read_through_local(&one)
                .contains("REV_TYPED")
                .then_some(())
        },
        "input typed on the remote server in A's terminal",
    );
}

#[test]
fn a_local_write_between_the_remote_servers_read_and_write_is_kept() {
    if !core_backend_enabled() {
        return;
    }
    let mut pair = Pair::new();
    pair.start_remote_server(&[("HERDR_TEST_LAYOUT_WRITE_PAUSE_MS", "1500")]);
    let one = pair.run_remote_terminal();
    let two = pair.run_remote_terminal();
    pair.write_remote_doc(app_layout(
        "race",
        (local_address(&one), "first"),
        local_address(&two),
    ));
    let first = wait_for(
        || {
            pair.remote_panes()
                .into_iter()
                .find(|pane| pane["label"].as_str() == Some("first"))
                .and_then(|pane| pane["pane_id"].as_str().map(str::to_owned))
        },
        "the first pane",
    );
    let (_, version) = pair.remote_doc();

    std::thread::scope(|scope| {
        let rename = scope.spawn(|| {
            pair.remote_api("pane.rename", json!({"pane_id": first, "label": "tui"}));
        });
        // The remote server has read box's document and pauses; herdr-app writes through A now.
        std::thread::sleep(Duration::from_millis(500));
        let (mut doc, _) = pair.remote_doc();
        doc["spaces"][0]["name"] = json!("renamed-in-app");
        pair.write_remote_doc(doc);
        rename.join().unwrap();
    });
    let (doc, after) = pair.remote_doc();
    assert_eq!(doc["spaces"][0]["name"], "renamed-in-app", "{doc:#}");
    assert_eq!(
        by_id(&doc["spaces"][0]["tabs"][0]["root"], "p-one").unwrap()["title"],
        "tui",
        "{doc:#}"
    );
    assert_eq!(after, version + 2);
    wait_for(
        || pair.remote_workspace("renamed-in-app"),
        "the remote server to show herdr-app's rename",
    );
}

#[test]
fn detach_and_restart_on_the_remote_keeps_terminals_and_the_document() {
    if !core_backend_enabled() {
        return;
    }
    let mut pair = Pair::new();
    pair.start_remote_server(&[]);
    pair.remote_workspace_with_split("kept");
    let addresses = wait_for_remote_space(&pair, "kept", 2);
    let pids: Vec<u64> = addresses
        .iter()
        .map(|address| pair.live_pid(address).unwrap())
        .collect();
    let (doc, version) = pair.remote_doc();

    pair.end_remote_server("detach");
    for (address, pid) in addresses.iter().zip(&pids) {
        assert_eq!(
            pair.live_pid(address),
            Some(*pid),
            "{address} outlives the detach"
        );
    }
    assert_eq!(
        pair.remote_doc().1,
        version,
        "detach leaves the document alone"
    );

    // The bridge restarts the server this way after installing a new build.
    pair.start_remote_server(&[]);
    wait_for(
        || {
            let workspace = pair.remote_workspace("kept")?;
            (workspace["pane_count"] == 2).then_some(())
        },
        "the restarted server to take the panes back",
    );
    for (address, pid) in addresses.iter().zip(&pids) {
        assert_eq!(
            pair.live_pid(address),
            Some(*pid),
            "{address} keeps its program"
        );
    }
    let (after, after_version) = pair.remote_doc();
    assert_eq!(
        after_version, version,
        "the restart does not write the document"
    );
    assert_eq!(after, doc);

    let pane = pair.remote_panes()[0]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    pair.type_into_remote_pane(&pane, "printf 'AFTER_%s\\n' RESTART");
    wait_for(
        || {
            addresses
                .iter()
                .any(|address| pair.read_through_local(address).contains("AFTER_RESTART"))
                .then_some(())
        },
        "input after the restart seen through A",
    );
}

#[test]
fn stop_and_start_on_the_remote_brings_the_layout_back_with_fresh_shells() {
    if !core_backend_enabled() {
        return;
    }
    let mut pair = Pair::new();
    pair.start_remote_server(&[]);
    pair.remote_workspace_with_split("back");
    let old = wait_for_remote_space(&pair, "back", 2);
    let (doc, _) = pair.remote_doc();
    let space_id = space_named(&doc, "back").unwrap()["id"].clone();

    pair.end_remote_server("stop");
    wait_for(
        || {
            old.iter()
                .all(|address| pair.live_pid(address).is_none())
                .then_some(())
        },
        "stop to end the remote programs",
    );

    pair.start_remote_server(&[]);
    let new = wait_for(
        || {
            let (doc, _) = pair.remote_doc();
            let addresses: Vec<String> = space_addresses(&doc, "back")
                .iter()
                .map(|address| on_machine(address))
                .collect();
            (addresses.len() == 2 && addresses.iter().all(|address| !old.contains(address)))
                .then_some(addresses)
        },
        "box's document to name the fresh shells",
    );
    let (doc, _) = pair.remote_doc();
    assert_eq!(
        space_named(&doc, "back").unwrap()["id"],
        space_id,
        "{doc:#}"
    );
    for address in &new {
        assert!(pair.live_pid(address).is_some(), "{address} runs");
    }
    let workspace = pair.remote_workspace("back").unwrap();
    assert_eq!(workspace["pane_count"], 2, "{workspace}");
}

type Screen = Arc<Mutex<Vec<u8>>>;

fn drain(mut reader: Box<dyn Read + Send>) -> Screen {
    let screen: Screen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&screen);
    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        while let Ok(len) = reader.read(&mut buffer) {
            if len == 0 {
                break;
            }
            sink.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(&buffer[..len]);
        }
    });
    screen
}

fn screen_text(screen: &Screen) -> String {
    let bytes = screen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    terminal_screen::text(&bytes, 100, 30)
}

#[test]
fn a_split_made_through_the_bridged_client_lands_in_the_remote_document() {
    if !core_backend_enabled() {
        return;
    }
    let pair = Pair::new();
    let root = pair.root.clone();
    let remote = pair.remote.clone();

    // On box: the fork at its own install path, and an upstream-looking herdr first on PATH.
    let fork_dir = remote.join(".local/share/herdr-tui/bin");
    fs::create_dir_all(&fork_dir).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_herdr"), fork_dir.join("herdr")).unwrap();
    let upstream_dir = remote.join("upstream-bin");
    fs::create_dir_all(&upstream_dir).unwrap();
    let upstream_calls = root.join("upstream-calls");
    let upstream = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {calls}\ncase \"$*\" in\n  *'status client --json'*) \
         echo '{{\"version\":\"0.9.5\",\"protocol\":22,\"endpoint_protocol_generation\":1,\"endpoint_capabilities\":[\"surface_interest\",\"presentation_effects_fence\",\"health_check\"],\"remote_host_bridge\":true}}' ;;\n  \
         *--version*) echo 'herdr 0.9.5' ;;\nesac\nexit 0\n",
        calls = upstream_calls.display(),
    );
    write_script(&upstream_dir.join("herdr"), &upstream);

    // herdr's own ssh runs each remote command line in box's environment.
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let ssh_commands = root.join("ssh-commands");
    let box_env = remote_env(&remote, &root.join("hcbin"))
        .into_iter()
        .map(|(key, value)| match key {
            "PATH" => format!("PATH={}:{value}", upstream_dir.display()),
            _ => format!("{key}={value}"),
        })
        .collect::<Vec<_>>()
        .join(" ");
    write_script(
        &bin.join("ssh"),
        &format!(
            "#!/bin/sh\ncontrol=; previous=; configuration=\nfor arg do\n  \
             if [ \"$previous\" = -S ]; then control=$arg; fi\n  if [ \"$arg\" = -G ]; then configuration=yes; fi\n  \
             previous=$arg; last=$arg\ndone\nif [ -n \"$configuration\" ]; then printf 'controlpath %s\\n' \"$control\"; exit 0; fi\n\
             printf '%s\\n' \"$last\" >> {log}\ncd {home}\nexec env -i {box_env} SHELL=/bin/sh /bin/sh -c \"$last\"\n",
            log = ssh_commands.display(),
            home = remote.display(),
        ),
    );

    let resolved = Command::new("/bin/sh")
        .args([
            "-c",
            &format!("exec env -i {box_env} /bin/sh -c 'command -v herdr'"),
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&resolved.stdout).trim(),
        upstream_dir.join("herdr").display().to_string(),
        "upstream is box's shell herdr"
    );

    // The local client: a saved machine `box`, session `rs`, selected; no local server.
    let config_dir = root.join("c").join(app_dir());
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("config.toml"), "onboarding = false\n").unwrap();
    let catalog_dir = root.join("s").join(app_dir()).join("client");
    fs::create_dir_all(&catalog_dir).unwrap();
    let profile = "0123456789abcdef0123456789abcdef";
    fs::write(
        catalog_dir.join("endpoints.json"),
        json!({"version": 1, "selected_profile": profile,
               "ssh": [{"id": profile, "label": MACHINE, "target": MACHINE,
                        "session": REMOTE_SESSION, "enabled": true}]})
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(root.join("home")).unwrap();

    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut client = CommandBuilder::new(env!("CARGO_BIN_EXE_herdr"));
    client.env_clear();
    client.arg("client");
    for (key, value) in [
        ("HOME", root.join("home")),
        (
            "PATH",
            PathBuf::from(format!("{}:/usr/bin:/bin", bin.display())),
        ),
        ("XDG_CONFIG_HOME", root.join("c")),
        ("XDG_STATE_HOME", root.join("s")),
        ("XDG_RUNTIME_DIR", root.join("runtime")),
        ("HERDR_SOCKET_PATH", root.join("runtime/herdr.sock")),
    ] {
        client.env(key, value);
    }
    client.env("TERM", "xterm-256color");
    client.env("SHELL", "/bin/sh");
    client.env("HERDR_DISABLE_SOUND", "1");
    client.env("HERDR_MACHINE_SYNC", "0");
    let mut child = pty.slave.spawn_command(client).unwrap();
    support::register_spawned_herdr_pid(child.process_id());
    drop(pty.slave);
    let screen = drain(pty.master.try_clone_reader().unwrap());
    let mut input = pty.master.take_writer().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        bridged_split(&pair, &screen, &mut *input, &ssh_commands, &upstream_calls)
    }));
    support::stop_spawned_herdr(&mut *child);
    let _ = child.wait();
    support::unregister_spawned_herdr_pid(child.process_id());
    drop(input);
    drop(pty.master);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    assert_eq!(
        fs::read_to_string(upstream_dir.join("herdr")).unwrap(),
        upstream,
        "upstream herdr is not replaced"
    );
    assert!(fs::symlink_metadata(fork_dir.join("herdr"))
        .unwrap()
        .file_type()
        .is_symlink());
}

fn bridged_split(
    pair: &Pair,
    screen: &Screen,
    input: &mut dyn Write,
    ssh_commands: &Path,
    upstream_calls: &Path,
) {
    // The bridge starts box's server itself, with core, sharing and the core session forced.
    support::wait_for_socket(&pair.remote_client_socket(), Duration::from_secs(90));
    let bridge = wait_for(
        || {
            fs::read_to_string(ssh_commands)
                .ok()?
                .lines()
                .find_map(|line| {
                    line.contains("remote-client-bridge")
                        .then(|| line.to_owned())
                })
        },
        "the bridge command",
    );
    for expected in [
        "HERDR_CORE_BACKEND=1",
        "HERDR_CORE_REQUIRED=1",
        "HERDR_SHARE_LAYOUT=1",
        &format!("HERDR_CORE_SESSION={REMOTE_SESSION}"),
        ".local/share/herdr-tui/bin/herdr",
    ] {
        assert!(bridge.contains(expected), "{expected} in {bridge}");
    }
    let status = pair
        .remote_herdr(&["status", "server", "--json"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["backend"]["kind"], "core", "{status}");
    assert_eq!(
        status["backend"]["core_session"], REMOTE_SESSION,
        "{status}"
    );
    assert_eq!(status["capabilities"]["shared_layout"], true, "{status}");
    assert_eq!(
        status["capabilities"]["build"]["fork"], "herdr-tui",
        "{status}"
    );

    let created = pair.remote_api(
        "workspace.create",
        json!({"cwd": "/tmp", "focus": true, "label": "bridged"}),
    );
    let pane = created["root_pane"]["pane_id"].as_str().unwrap().to_owned();
    pair.type_into_remote_pane(&pane, "printf 'BRIDGE_%s\\n' READY");
    wait_for(
        || screen_text(screen).contains("BRIDGE_READY").then_some(()),
        "the remote pane on the client's screen",
    );
    // Typing through the client reaches box.
    wait_for(
        || {
            if screen_text(screen).contains("CLIENT_TYPED") {
                return Some(());
            }
            input.write_all(b"printf 'CLIENT_%s\\n' TYPED\r").unwrap();
            input.flush().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            None
        },
        "input typed in the client",
    );
    wait_for_remote_space(pair, "bridged", 1);

    // prefix (ctrl+b), then v: split side by side.
    input.write_all(b"\x02v").unwrap();
    input.flush().unwrap();
    let addresses = wait_for_remote_space(pair, "bridged", 2);
    for address in &addresses {
        assert!(pair.live_pid(address).is_some(), "{address} runs");
    }
    wait_for(
        || {
            let workspace = pair.remote_workspace("bridged")?;
            (workspace["pane_count"] == 2).then_some(())
        },
        "the split on the remote server",
    );

    // The upstream herdr on box's PATH was never asked to serve, bridge or install.
    let calls = fs::read_to_string(upstream_calls).unwrap_or_default();
    for forbidden in ["server", "remote-client-bridge", "remote-api-bridge"] {
        assert!(
            !calls.lines().any(|line| line.contains(forbidden)),
            "upstream herdr was asked to {forbidden}: {calls}"
        );
    }
}
