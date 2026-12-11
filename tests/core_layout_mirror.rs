//! herdr-app's layout document is shared: these tests play herdr-app, starting terminals with
//! hc and writing the `herdr-app` document themselves, and check what the TUI writes back.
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
        self.start_server_with(&[])
    }

    fn start_server_with(&self, env: &[(&str, &str)]) -> Server {
        let child = Command::new(env!("CARGO_BIN_EXE_herdr"))
            .arg("server")
            .envs(env.iter().copied())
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

    fn doc(&self) -> (Value, u64) {
        let doc = self.core("doc.get", json!({"name": DOC}));
        (doc["value"].clone(), doc["version"].as_u64().unwrap())
    }

    fn terminal_labels(&self, address: &str) -> Value {
        self.core("terminal.list", json!({"all": true}))["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|terminal| terminal["address"].as_str() == Some(address))
            .map(|terminal| terminal["labels"].clone())
            .unwrap_or(Value::Null)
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
fn herdr_app_layout_is_mirrored_and_server_stop_ends_its_terminals() {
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

    // Focus, zoom, typing and scrolling are per device: they never write.
    let first = base.pane_labelled("renamed").unwrap();
    let second = base.pane_labelled("second").unwrap();
    base.api("pane.focus", json!({"pane_id": second}));
    base.api("pane.zoom", json!({"pane_id": first, "mode": "on"}));
    base.api("pane.zoom", json!({"pane_id": first, "mode": "off"}));
    base.api(
        "pane.send_text",
        json!({"pane_id": first, "text": "true\r"}),
    );
    base.api(
        "pane.scroll",
        json!({"pane_id": first, "offset_from_bottom": 2}),
    );
    // A change herdr does not make in a shared layout is refused and writes nothing.
    let refused = base.api_response(
        "layout.apply",
        json!({"tab_id": tabs[0]["tab_id"], "root": {"type": "pane"}}),
    );
    assert!(refused.get("error").is_some(), "{refused}");
    assert_eq!(base.mirrored_panes().len(), 3);
    assert_eq!(
        base.doc_version(),
        version,
        "nothing above writes the document"
    );

    // Stopping the server ends the shared terminals as it ends native panes; the server
    // leaves the document as it is (herdr-app prunes the dead panes itself).
    base.api("server.stop", json!({}));
    server.wait_for_exit();
    wait_for(
        || (!base.terminal_live(&one) && !base.terminal_live(&two)).then_some(()),
        "server stop to end the shared terminals",
    );
    assert_eq!(base.doc_version(), version);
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

/// One production source calls the core's document write method: the shared layout's writer.
#[test]
fn only_the_layout_writer_writes_a_core_document() {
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
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    sources(&src, &mut found);
    assert!(found.len() > 100, "found {} sources", found.len());
    let method = ["doc", "set"].join(".");
    let writers = found
        .iter()
        .filter(|path| fs::read_to_string(path).unwrap().contains(&method))
        .collect::<Vec<_>>();
    assert_eq!(
        writers,
        vec![&src.join("core_backend.rs")],
        "{method} appears in {writers:?}"
    );
}

fn block_by_address<'a>(node: &'a Value, address: &str) -> Option<&'a Value> {
    if node["content"]["terminal"].as_str() == Some(address) {
        return Some(node);
    }
    node["children"]
        .as_array()?
        .iter()
        .find_map(|child| block_by_address(child, address))
}

fn blocks(node: &Value, out: &mut Vec<Value>) {
    if node["type"] == "block" {
        out.push(node.clone());
    }
    for child in node["children"].as_array().into_iter().flatten() {
        blocks(child, out);
    }
}

fn tab_blocks(doc: &Value, tab: usize) -> Vec<Value> {
    let mut out = Vec::new();
    blocks(&doc["spaces"][0]["tabs"][tab]["root"], &mut out);
    out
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

#[test]
fn tui_edits_land_in_the_document_with_live_labelled_terminals() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let _server = base.start_server();
    let one = base.run_terminal();
    let two = base.run_terminal();
    base.write_layout(layout("edit-space", "main", (&one, "first"), &two));
    wait_for(
        || (base.mirrored_panes().len() == 3).then_some(()),
        "three panes",
    );
    let first = base.pane_labelled("first").unwrap();

    // A split runs its terminal with herdr-app's labels, then adds its block.
    let split = base.api(
        "pane.split",
        json!({"target_pane_id": first, "direction": "down"}),
    );
    assert!(split["pane"]["pane_id"].is_string(), "{split}");
    let (doc, _) = base.doc();
    let blocks = tab_blocks(&doc, 0);
    assert_eq!(blocks.len(), 4, "{doc:#}");
    let new = blocks
        .iter()
        .find(|block| {
            let address = block["content"]["terminal"].as_str().unwrap_or_default();
            !address.is_empty() && address != one && address != two
        })
        .cloned()
        .unwrap_or_else(|| panic!("a new terminal block: {doc:#}"));
    let address = new["content"]["terminal"].as_str().unwrap().to_owned();
    assert!(base.terminal_live(&address), "{address} runs");
    let labels = base.terminal_labels(&address);
    assert_eq!(labels["herdr.space"], "s-test", "{labels}");
    assert_eq!(labels["herdr.tab"], "tb-test", "{labels}");
    assert_eq!(labels["herdr.seen"], "0", "{labels}");
    assert!(labels["herdr.session"].is_string() && labels["herdr.terminal"].is_string());
    let wrapper = &doc["spaces"][0]["tabs"][0]["root"]["children"][0];
    assert_eq!(wrapper["type"], "column", "{doc:#}");
    assert_eq!(
        wrapper["size"],
        json!({"weight": 0.6}),
        "the wrapper takes the slot size"
    );
    assert_eq!(doc["spaces"][0]["color"], "teal", "unknown keys survive");
    wait_for(
        || (base.mirrored_panes().len() == 4).then_some(()),
        "four panes",
    );

    // Rename and resize land.
    base.api("pane.rename", json!({"pane_id": first, "label": "web"}));
    let (doc, _) = base.doc();
    assert_eq!(
        block_by_address(&doc["spaces"][0]["tabs"][0]["root"], &one).unwrap()["title"],
        "web"
    );
    let workspace = base.mirrored_workspace("edit-space").unwrap()["workspace_id"].clone();
    let tab = base.api("tab.list", json!({"workspace_id": workspace}))["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tab| tab["label"] == "main")
        .unwrap()["tab_id"]
        .clone();
    let before = base.doc_version();
    base.api(
        "layout.set_split_ratio",
        json!({"tab_id": tab, "path": [], "ratio": 0.3}),
    );
    let (doc, version) = wait_for(
        || {
            let (doc, version) = base.doc();
            (version > before).then_some((doc, version))
        },
        "the drag's ratio once it rests",
    );
    assert_eq!(version, before + 1, "one write per drag");
    let root = &doc["spaces"][0]["tabs"][0]["root"];
    let first_weight = root["children"][0]["size"]["weight"].as_f64().unwrap();
    let second_weight = root["children"][1]["size"]["weight"].as_f64().unwrap();
    assert!((first_weight - 0.3).abs() < 1e-4, "{first_weight}");
    assert!((second_weight - 0.7).abs() < 1e-4, "{second_weight}");

    if let Some(dir) = std::env::var_os("HERDR_TEST_DUMP_LAYOUTS") {
        fs::write(
            Path::new(&dir).join("integration-split-rename-resize.json"),
            serde_json::to_vec_pretty(&doc).unwrap(),
        )
        .unwrap();
    }

    // Closing ends the terminal and removes its block.
    let new_pane = split["pane"]["pane_id"].as_str().unwrap();
    base.api("pane.close", json!({"pane_id": new_pane}));
    wait_for(
        || (!base.terminal_live(&address)).then_some(()),
        "the closed terminal to end",
    );
    let (doc, _) = base.doc();
    assert!(block_by_address(&doc["spaces"][0]["tabs"][0]["root"], &address).is_none());
    assert_eq!(tab_blocks(&doc, 0).len(), 3);
    assert!(base.terminal_live(&one) && base.terminal_live(&two));
    base.api("server.stop", json!({}));
}

#[test]
fn a_foreign_write_between_read_and_write_is_retried_and_both_edits_survive() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let _server = base.start_server_with(&[("HERDR_TEST_LAYOUT_WRITE_PAUSE_MS", "1500")]);
    let one = base.run_terminal();
    let two = base.run_terminal();
    base.write_layout(layout("race-space", "main", (&one, "first"), &two));
    wait_for(|| base.pane_labelled("first"), "the first pane");
    let first = base.pane_labelled("first").unwrap();
    let version = base.doc_version();

    std::thread::scope(|scope| {
        let rename = scope.spawn(|| {
            base.api("pane.rename", json!({"pane_id": first, "label": "tui"}));
        });
        // herdr has read the document and pauses before writing; herdr-app writes now.
        std::thread::sleep(Duration::from_millis(500));
        let (mut doc, _) = base.doc();
        doc["spaces"][0]["name"] = json!("from-app");
        base.write_layout(doc);
        rename.join().unwrap();
    });
    let (doc, after) = base.doc();
    assert_eq!(
        doc["spaces"][0]["name"], "from-app",
        "the foreign edit survives"
    );
    let root = &doc["spaces"][0]["tabs"][0]["root"];
    assert_eq!(
        by_id(root, "p-one").unwrap()["title"],
        "tui",
        "the TUI's edit landed"
    );
    assert_eq!(after, version + 2);
    base.api("server.stop", json!({}));
}

#[test]
fn a_document_with_an_unknown_node_type_refuses_writes() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let _server = base.start_server();
    let one = base.run_terminal();
    let two = base.run_terminal();
    let mut value = layout("newer-space", "main", (&one, "first"), &two);
    value["spaces"][0]["tabs"][0]["root"]["children"][1]["children"][1] =
        json!({"id": "p-new", "type": "sidebar", "children": []});
    let version = base.write_layout(value.clone());
    let first = wait_for(|| base.pane_labelled("first"), "the first pane");
    for response in [
        base.api_response("pane.rename", json!({"pane_id": first, "label": "x"})),
        base.api_response(
            "pane.split",
            json!({"target_pane_id": first, "direction": "right"}),
        ),
        base.api_response("pane.close", json!({"pane_id": first})),
    ] {
        assert_eq!(error_code(&response), Some("mirrored_layout"), "{response}");
    }
    assert_eq!(base.doc(), (value, version), "nothing was written");
    assert!(base.terminal_live(&one), "a refused close ends nothing");
    base.api("server.stop", json!({}));
}

/// The value a shell in `address` printed after `NAME=`, from a line that is not the command.
fn printed(base: &Base, address: &str, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    base.terminal_text(address).lines().find_map(|line| {
        let value = line.trim().strip_prefix(&prefix)?;
        (!value.contains('$') && !value.is_empty()).then(|| value.to_owned())
    })
}

#[test]
fn a_tui_made_shared_pane_has_its_herdr_identity_in_the_environment() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let _server = base.start_server();
    let one = base.run_terminal();
    let two = base.run_terminal();
    base.write_layout(layout("env-space", "main", (&one, "first"), &two));
    let first = wait_for(|| base.pane_labelled("first"), "the first pane");

    let split = base.api(
        "pane.split",
        json!({"target_pane_id": first, "direction": "right"}),
    );
    let pane = &split["pane"];
    let pane_id = pane["pane_id"].as_str().unwrap().to_owned();
    let (doc, _) = base.doc();
    let address = tab_blocks(&doc, 0)
        .iter()
        .filter_map(|block| block["content"]["terminal"].as_str().map(str::to_owned))
        .find(|address| *address != one && *address != two)
        .unwrap_or_else(|| panic!("a new terminal block: {doc:#}"));
    wait_for(
        || (base.mirrored_panes().len() == 4).then_some(()),
        "four panes",
    );
    base.api(
        "pane.send_text",
        json!({"pane_id": pane_id, "text": "echo ID=$HERDR_PANE_ID; echo TAB=$HERDR_TAB_ID; \
               echo WS=$HERDR_WORKSPACE_ID; echo ENV=$HERDR_ENV; \
               echo SOCK=$HERDR_SOCKET_PATH; echo BIN=$HERDR_BIN_PATH\r"}),
    );
    let printed_id = wait_for(|| printed(&base, &address, "ID"), "the pane id echoed");
    assert_eq!(printed_id, pane_id, "{}", base.terminal_text(&address));
    let tab = wait_for(|| printed(&base, &address, "TAB"), "the tab id echoed");
    assert_eq!(tab, pane["tab_id"].as_str().unwrap());
    let workspace = wait_for(|| printed(&base, &address, "WS"), "the workspace id");
    assert_eq!(workspace, pane["workspace_id"].as_str().unwrap());
    wait_for(|| printed(&base, &address, "ENV"), "a non-empty HERDR_ENV");
    let socket = wait_for(|| printed(&base, &address, "SOCK"), "the socket path");
    assert_eq!(Path::new(&socket), base.socket.as_path());
    let bin = wait_for(|| printed(&base, &address, "BIN"), "the herdr binary");
    assert!(Path::new(&bin).exists(), "{bin}");

    // The id the program sees names its pane for the CLI too.
    let output = Command::new(env!("CARGO_BIN_EXE_herdr"))
        .args(["pane", "get", &printed_id])
        .env("XDG_CONFIG_HOME", &base.config_home)
        .env("XDG_RUNTIME_DIR", &base.runtime_dir)
        .env("HERDR_SOCKET_PATH", &base.socket)
        .env_remove("HERDR_CLIENT_SOCKET_PATH")
        .env_remove("HERDR_SESSION")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains(&pane_id), "{stdout}");
    base.api("server.stop", json!({}));
}

// Stage 3: the document holds every workspace.

impl Base {
    fn data_dir(&self) -> PathBuf {
        self.config_home.join(if cfg!(debug_assertions) {
            "herdr-dev"
        } else {
            "herdr"
        })
    }

    fn write_session(&self, session: &Value) {
        fs::write(
            self.data_dir().join("session.json"),
            serde_json::to_vec_pretty(session).unwrap(),
        )
        .unwrap();
    }

    fn session(&self) -> Option<Value> {
        let text = fs::read_to_string(self.data_dir().join("session.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Runs the herdr CLI against this test's server; returns exit code and stdout.
    fn cli(&self, args: &[&str]) -> (i32, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_herdr"))
            .args(args)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("HERDR_SOCKET_PATH", &self.socket)
            .env_remove("HERDR_CLIENT_SOCKET_PATH")
            .env_remove("HERDR_ENV")
            .env_remove("HERDR_PANE_ID")
            .output()
            .unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    }

    fn server_log(&self) -> String {
        fs::read_dir(self.data_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".log"))
            .filter_map(|entry| fs::read_to_string(entry.path()).ok())
            .collect()
    }

    fn workspaces(&self) -> Vec<Value> {
        self.api("workspace.list", json!({}))["workspaces"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn shell_pids(&self) -> Vec<(String, u64)> {
        let mut pids: Vec<(String, u64)> = self.api("pane.list", json!({}))["panes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pane| {
                let pane_id = pane["pane_id"].as_str()?.to_owned();
                let info = self.api("pane.process_info", json!({"pane_id": pane_id}));
                let pid = find_key(&info, "shell_pid").and_then(Value::as_u64)?;
                Some((pane_id, pid))
            })
            .collect();
        pids.sort();
        pids
    }
}

fn find_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|value| find_key(value, key))),
        Value::Array(items) => items.iter().find_map(|value| find_key(value, key)),
        _ => None,
    }
}

/// One saved workspace: a tab split side by side and a tab with one pane.
fn saved_session(root: &Path, id: &str, label: &str) -> Value {
    let cwd = root.display().to_string();
    let pane = json!({"cwd": cwd});
    json!({"version": 3, "active": 0, "selected": 0, "workspaces": [{
        "id": id, "custom_name": label, "identity_cwd": cwd,
        "public_pane_numbers": {"1": 1, "2": 2, "3": 3}, "next_public_pane_number": 4,
        "public_tab_numbers": [1, 2], "next_public_tab_number": 3,
        "tabs": [
            {"custom_name": null, "layout": {"Split": {"direction": "Horizontal", "ratio": 0.5,
                "first": {"Pane": 1}, "second": {"Pane": 2}}},
             "panes": {"1": pane, "2": pane}, "zoomed": false, "focused": 2, "root_pane": 1},
            {"custom_name": "logs", "layout": {"Pane": 3}, "panes": {"3": pane},
             "zoomed": false, "focused": 3, "root_pane": 3}
        ],
        "active_tab": 0
    }]})
}

/// Reads the document the way herdr-app does and returns each space's terminal addresses.
fn herdr_app_reader(doc: &Value) -> Vec<(String, Vec<String>)> {
    let spaces = doc["spaces"].as_array().expect("spaces is a list");
    spaces
        .iter()
        .map(|space| {
            for key in ["id", "name", "folder"] {
                assert!(space[key].is_string(), "space {key}: {space}");
            }
            let mut addresses = Vec::new();
            for tab in space["tabs"].as_array().expect("tabs is a list") {
                assert_eq!(tab["root"]["id"], tab["id"], "a tab root has the tab's id");
                assert_eq!(tab["root"]["type"], "row");
                let mut found = Vec::new();
                blocks(&tab["root"], &mut found);
                for block in found {
                    assert!(block["content"].is_object(), "a block has content: {block}");
                    if let Some(address) = block["content"]["terminal"].as_str() {
                        addresses.push(address.to_owned());
                    }
                }
            }
            (space["id"].as_str().unwrap().to_owned(), addresses)
        })
        .collect()
}

#[test]
fn an_empty_document_is_seeded_from_the_saved_session() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    base.write_session(&saved_session(&base.root, "w5", "seeded"));
    let _server = base.start_server();
    let doc = wait_for(
        || {
            let (doc, version) = base.doc();
            (version > 0).then_some(doc)
        },
        "the seeded document",
    );
    let spaces = herdr_app_reader(&doc);
    assert_eq!(spaces.len(), 1, "{doc}");
    let (space_id, addresses) = &spaces[0];
    assert_eq!(addresses.len(), 3);
    let space = &doc["spaces"][0];
    assert_eq!(space["name"], "seeded");
    assert_eq!(space["herdr_tui"]["source"], "w5");
    assert_eq!(space["tabs"][1]["name"], "logs");
    for address in addresses {
        assert!(base.terminal_live(address), "{address} runs");
        let labels = base.terminal_labels(address);
        assert_eq!(labels["herdr.space"].as_str(), Some(space_id.as_str()));
        assert!(labels["herdr.terminal"].is_string(), "{labels}");
    }
    let workspaces = base.workspaces();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["workspace_id"], "w5", "the saved id is kept");
    assert_eq!(workspaces[0]["label"], "seeded");
    assert_eq!(workspaces[0]["mirrored"], true);
    // session.json keeps a marked copy of the space and the private data by address.
    let session = wait_for(
        || {
            base.session().filter(|session| {
                session["shared_layout"]["panes"]
                    .as_object()
                    .is_some_and(|panes| panes.len() == 3)
            })
        },
        "session.json with the shared layout's private data",
    );
    assert_eq!(session["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(
        session["workspaces"][0]["shared_space"].as_str(),
        Some(space_id.as_str())
    );
    for address in addresses {
        assert!(
            session["shared_layout"]["panes"][address]["key"].is_string(),
            "{session}"
        );
    }
    base.api("server.stop", json!({}));
}

#[test]
fn workspace_create_from_the_cli_adds_a_shared_space() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let _server = base.start_server();
    let cwd = base.root.display().to_string();
    let (code, out) = base.cli(&["workspace", "create", "--cwd", &cwd, "--label", "made"]);
    assert_eq!(code, 0, "{out}");
    let (doc, version) = base.doc();
    assert_eq!(version, 1);
    let spaces = herdr_app_reader(&doc);
    assert_eq!(spaces.len(), 1);
    let (space_id, addresses) = &spaces[0];
    assert_eq!(addresses.len(), 1);
    let space = &doc["spaces"][0];
    assert_eq!(space["name"], "made");
    assert_eq!(space["folder"].as_str(), Some(cwd.as_str()));
    assert_eq!(space["tabs"].as_array().unwrap().len(), 1);
    assert!(base.terminal_live(&addresses[0]));
    let labels = base.terminal_labels(&addresses[0]);
    assert_eq!(labels["herdr.space"].as_str(), Some(space_id.as_str()));
    assert_eq!(labels["herdr.tab"], space["tabs"][0]["id"]);
    assert!(labels["herdr.session"].is_string(), "{labels}");
    let workspaces = base.workspaces();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["label"], "made");
    base.api("server.stop", json!({}));
}

#[test]
fn saved_workspaces_beside_a_full_document_wait_for_layout_import() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let one = base.run_terminal();
    let two = base.run_terminal();
    let version = base.write_layout(layout("theirs", "main", (&one, "one"), &two));
    base.write_session(&saved_session(&base.root, "w5", "saved"));
    let _server = base.start_server();
    wait_for(
        || base.mirrored_workspace("theirs"),
        "herdr-app's space as a workspace",
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(base.doc_version(), version, "start-up writes nothing");
    assert_eq!(base.workspaces().len(), 1, "nothing merged");
    let log = wait_for(
        || {
            let log = base.server_log();
            log.contains("herdr layout import").then_some(log)
        },
        "the notice about saved workspaces",
    );
    assert!(
        log.contains("1 saved workspace is not in herdr-app's layout"),
        "{log}"
    );

    let (code, out) = base.cli(&["layout", "import"]);
    assert_eq!(code, 0, "{out}");
    let added: Value = serde_json::from_str(&out).unwrap();
    let added = find_key(&added, "workspaces").cloned().unwrap();
    assert_eq!(added.as_array().unwrap().len(), 1, "{added}");
    assert_eq!(added[0]["label"], "saved");
    let (doc, after) = base.doc();
    assert_eq!(after, version + 1);
    let spaces = herdr_app_reader(&doc);
    assert_eq!(spaces.len(), 2);
    assert_eq!(spaces[0].1, vec![one.clone(), two.clone()]);
    for address in &spaces[1].1 {
        assert!(base.terminal_live(address));
    }
    assert_eq!(base.workspaces().len(), 2);

    let (code, out) = base.cli(&["layout", "import"]);
    assert_eq!(code, 0, "{out}");
    let again: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(find_key(&again, "workspaces"), Some(&json!([])), "{again}");
    assert_eq!(
        base.doc_version(),
        version + 1,
        "a second import adds nothing"
    );
    base.api("server.stop", json!({}));
}

#[test]
fn a_killed_server_takes_back_its_shared_panes_on_restart() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let mut server = base.start_server();
    let cwd = base.root.display().to_string();
    let created = base.api(
        "workspace.create",
        json!({"cwd": cwd, "label": "kept", "focus": true}),
    );
    assert!(created.get("workspace").is_some(), "{created}");
    let root_pane = base.api("pane.list", json!({}))["panes"][0]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    base.api(
        "pane.split",
        json!({"target_pane_id": root_pane, "direction": "right"}),
    );
    let before = wait_for(
        || {
            let pids = base.shell_pids();
            (pids.len() == 2).then_some(pids)
        },
        "two panes with shells",
    );
    let (doc_before, version) = base.doc();
    wait_for(
        || {
            base.session().filter(|session| {
                session["shared_layout"]["panes"]
                    .as_object()
                    .is_some_and(|panes| panes.len() == 2)
            })
        },
        "the private data saved",
    );
    unsafe {
        libc::kill(server.child.id() as libc::pid_t, libc::SIGKILL);
    }
    server.wait_for_exit();

    let _server = base.start_server();
    let after = wait_for(
        || {
            let pids = base.shell_pids();
            (pids.len() == 2).then_some(pids)
        },
        "both panes back",
    );
    assert_eq!(after, before, "same panes, same programs");
    let workspaces = base.workspaces();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["label"], "kept");
    let (doc_after, version_after) = base.doc();
    assert_eq!(version_after, version, "restart writes nothing");
    assert_eq!(doc_after, doc_before);
    base.api("server.stop", json!({}));
}
