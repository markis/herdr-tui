//! With `[core] share_layout`, `herdr server stop` ends every pane's program and the next start
//! brings every pane back: a fresh shell in its saved folder under the same document ids, with
//! anything herdr-app pruned meanwhile recreated. A detach is not a stop: nothing is revived.
//! The test plays herdr-app through `hc connect`. Needs herdr-core and `HERDR_CORE_BACKEND=1`.
#![cfg(unix)]

pub mod support;

use std::collections::{BTreeMap, BTreeSet};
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
const SHARED: &str = "[core]\nenabled = true\nshare_layout = true\n";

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
        let root = PathBuf::from(format!("/tmp/hcv-{}-{nanos:x}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let config_home = root.join("c");
        let runtime_dir = root.join("runtime");
        let base = Self {
            socket: runtime_dir.join("herdr.sock"),
            root,
            config_home,
            runtime_dir,
        };
        fs::create_dir_all(base.data_dir()).unwrap();
        fs::create_dir_all(&base.runtime_dir).unwrap();
        fs::write(
            base.data_dir().join("config.toml"),
            format!("onboarding = false\n[terminal]\ndefault_shell = \"/bin/sh\"\n{SHARED}"),
        )
        .unwrap();
        support::register_runtime_dir(&base.runtime_dir);
        base
    }

    fn data_dir(&self) -> PathBuf {
        self.config_home.join(if cfg!(debug_assertions) {
            "herdr-dev"
        } else {
            "herdr"
        })
    }

    fn folder(&self, name: &str) -> PathBuf {
        let folder = self.root.join(name);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn herdr(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr"));
        command
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("HERDR_SOCKET_PATH", &self.socket)
            .env("HERDR_CORE_STATE_FROM_RUNTIME_DIR", "1")
            .env("SHELL", "/bin/sh")
            .env_remove("HERDR_CLIENT_SOCKET_PATH")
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

    fn api(&self, method: &str, params: Value) -> Value {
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
        let response: Value = serde_json::from_str(&line).unwrap();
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

    /// One JSON-RPC call to this test's isolated core, as herdr-app makes it.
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

    fn live_addresses(&self) -> BTreeSet<String> {
        self.core("terminal.list", json!({}))["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|terminal| terminal["state"].as_str() != Some("finished"))
            .filter_map(|terminal| terminal["address"].as_str().map(str::to_owned))
            .collect()
    }

    fn doc(&self) -> (Value, u64) {
        let reply = self.core("doc.get", json!({"name": DOC}));
        (reply["value"].clone(), reply["version"].as_u64().unwrap())
    }

    /// Writes the document as herdr-app would.
    fn write_doc(&self, value: Value) {
        let (_, version) = self.doc();
        self.core(
            "doc.set",
            json!({"name": DOC, "value": value, "version": version}),
        );
    }

    /// session.json, or null before the first save.
    fn session(&self) -> Value {
        fs::read_to_string(self.data_dir().join("session.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null)
    }

    fn panes(&self) -> Vec<Value> {
        self.api("pane.list", json!({}))["panes"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Pane id → its program's pid, for panes whose program runs.
    fn pane_pids(&self) -> BTreeMap<String, u64> {
        self.panes()
            .iter()
            .filter(|pane| pane["restore_error"].is_null())
            .filter_map(|pane| {
                let id = pane["pane_id"].as_str()?.to_owned();
                let info = self.api("pane.process_info", json!({"pane_id": id}));
                let pid = find_key(&info, "shell_pid")?.as_u64()?;
                Some((id, pid))
            })
            .collect()
    }

    fn read_pane(&self, pane_id: &str) -> String {
        self.api(
            "pane.read",
            json!({"pane_id": pane_id, "source": "recent", "lines": 200}),
        )
        .to_string()
    }

    fn wait_for_pane_text(&self, pane_id: &str, needle: &str) {
        wait_for(
            || self.read_pane(pane_id).contains(needle).then_some(()),
            needle,
        );
    }

    fn send(&self, pane_id: &str, text: &str) {
        self.api(
            "pane.send_text",
            json!({"pane_id": pane_id, "text": format!("{text}\r")}),
        );
    }

    /// Waits for `count` panes whose program runs.
    fn wait_for_live_panes(&self, count: usize) -> BTreeMap<String, u64> {
        wait_for(
            || {
                let pids = self.pane_pids();
                (pids.len() == count).then_some(pids)
            },
            &format!("{count} live panes"),
        )
    }

    /// Waits until the pane reports `folder` as its working folder.
    fn wait_for_cwd(&self, pane_id: &str, folder: &Path) {
        let folder = folder.display().to_string();
        wait_for(
            || {
                self.panes()
                    .iter()
                    .find(|pane| pane["pane_id"].as_str() == Some(pane_id))
                    .filter(|pane| pane["cwd"].as_str() == Some(folder.as_str()))
                    .map(|_| ())
            },
            &format!("{pane_id} in {folder}"),
        )
    }

    /// A shared workspace in `folder`; returns its first pane's id.
    fn create_workspace(&self, folder: &Path) -> String {
        let created = self.api(
            "workspace.create",
            json!({"cwd": folder.display().to_string(), "focus": true}),
        );
        let pane = find_key(&created, "pane_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                let workspace = created["workspace"]["workspace_id"].as_str()?;
                self.panes()
                    .into_iter()
                    .find(|pane| pane["workspace_id"].as_str() == Some(workspace))
                    .and_then(|pane| pane["pane_id"].as_str().map(str::to_owned))
            })
            .expect("the new workspace's pane");
        self.wait_for_cwd(&pane, folder);
        pane
    }

    /// Splits `pane` with a new pane in `folder`; returns the new pane's id.
    fn split(&self, pane: &str, folder: &Path) -> String {
        let before: BTreeSet<String> = self
            .panes()
            .iter()
            .filter_map(|pane| pane["pane_id"].as_str().map(str::to_owned))
            .collect();
        self.api(
            "pane.split",
            json!({"pane_id": pane, "direction": "right", "focus": false,
                   "cwd": folder.display().to_string()}),
        );
        let new = wait_for(
            || {
                self.panes()
                    .iter()
                    .filter_map(|pane| pane["pane_id"].as_str().map(str::to_owned))
                    .find(|id| !before.contains(id))
            },
            "the split pane",
        );
        self.wait_for_cwd(&new, folder);
        new
    }

    fn stop(&self, server: &mut Server) {
        self.api("server.stop", json!({}));
        server.wait_for_exit();
    }

    fn detach(&self, server: &mut Server) {
        self.api("server.detach", json!({}));
        server.wait_for_exit();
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

fn find_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|value| find_key(value, key))),
        Value::Array(items) => items.iter().find_map(|value| find_key(value, key)),
        _ => None,
    }
}

/// The document with every terminal address replaced by `*`, to compare ids and structure.
fn shape(doc: &Value) -> Value {
    fn walk(node: &mut Value) {
        if let Some(content) = node.get_mut("content") {
            content["terminal"] = json!("*");
        }
        if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
            children.iter_mut().for_each(walk);
        }
    }
    let mut doc = doc.clone();
    for space in doc["spaces"].as_array_mut().into_iter().flatten() {
        for tab in space["tabs"].as_array_mut().into_iter().flatten() {
            walk(&mut tab["root"]);
        }
    }
    doc
}

fn addresses(doc: &Value) -> BTreeSet<String> {
    fn walk(node: &Value, out: &mut BTreeSet<String>) {
        if let Some(address) = node["content"]["terminal"].as_str() {
            out.insert(address.to_owned());
        }
        for child in node["children"].as_array().into_iter().flatten() {
            walk(child, out);
        }
    }
    let mut out = BTreeSet::new();
    for space in doc["spaces"].as_array().into_iter().flatten() {
        for tab in space["tabs"].as_array().into_iter().flatten() {
            walk(&tab["root"], &mut out);
        }
    }
    out
}

fn stop_marker(base: &Base) -> Option<Value> {
    let session = base.session();
    let stopped = session["shared_layout"]["stopped"].clone();
    (!stopped.is_null()).then_some(stopped)
}

/// After the stop: every terminal ended, and session.json records the layout.
fn assert_stopped(base: &Base, doc: &Value) {
    wait_for(
        || base.live_addresses().is_empty().then_some(()),
        "server stop to end every terminal",
    );
    let stopped = stop_marker(base).expect("session.json records the stop");
    assert_eq!(&stopped["document"], doc, "the layout as it was");
}

/// Checks that `pane` runs a shell in `folder` that takes input.
fn assert_shell_in(base: &Base, pane: &str, folder: &Path, tag: &str) {
    base.send(pane, &format!("echo {tag}-$((40+2)) $(pwd)"));
    base.wait_for_pane_text(pane, &format!("{tag}-42 {}", folder.display()));
}

/// The pane holding the terminal at `address` in space `space`.
fn pane_at(base: &Base, space: &str, address: &str) -> String {
    let shared = wait_for(
        || {
            let shared = base.session()["shared_layout"].clone();
            shared["panes"].get(address)?;
            Some(shared)
        },
        "session.json to list the revived terminal",
    );
    let workspace = shared["spaces"][space]["workspace_id"].as_str().unwrap();
    let number = shared["panes"][address]["number"].as_u64().unwrap();
    format!("{workspace}:p{number}")
}

#[test]
fn stop_then_start_brings_back_live_shells_in_their_folders_under_the_same_ids() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let (left_dir, right_dir) = (base.folder("left"), base.folder("right"));
    let mut first = base.start_server();
    let left = base.create_workspace(&left_dir);
    let right = base.split(&left, &right_dir);
    let pane_ids: BTreeSet<String> = [left.clone(), right.clone()].into();
    let (doc, _) = base.doc();
    let old = addresses(&doc);
    assert_eq!(old.len(), 2, "{doc}");

    base.stop(&mut first);
    assert_stopped(&base, &doc);

    let mut second = base.start_server();
    base.wait_for_live_panes(2);
    let (revived, version) = base.doc();
    assert_eq!(
        shape(&revived),
        shape(&doc),
        "same spaces, tabs, blocks and ids"
    );
    let new = addresses(&revived);
    assert!(new.is_disjoint(&old), "new terminals: {new:?} vs {old:?}");
    let live = base.live_addresses();
    assert!(new.is_subset(&live), "{new:?} live in {live:?}");
    let now: BTreeSet<String> = base
        .panes()
        .iter()
        .filter_map(|pane| pane["pane_id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(now, pane_ids, "the same public pane ids");
    assert_shell_in(&base, &left, &left_dir, "left");
    assert_shell_in(&base, &right, &right_dir, "right");
    wait_for(
        || stop_marker(&base).is_none().then_some(()),
        "the stop marker to be cleared",
    );
    assert_eq!(base.doc().1, version, "one write brought everything back");

    base.stop(&mut second);
}

#[test]
fn stop_then_herdr_app_pruning_then_start_recreates_what_was_pruned() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let (a_dir, b_dir, c_dir) = (base.folder("a"), base.folder("b"), base.folder("c"));
    let mut first = base.start_server();
    let a = base.create_workspace(&a_dir);
    base.split(&a, &b_dir);
    base.create_workspace(&c_dir);
    let (doc, _) = base.doc();
    assert_eq!(doc["spaces"].as_array().unwrap().len(), 2, "{doc}");

    base.stop(&mut first);
    assert_stopped(&base, &doc);

    // herdr-app prunes the ended panes: the second block of the first space, and the whole
    // second space. It also gains a space of its own while herdr is down.
    let foreign = base.core(
        "terminal.run",
        json!({"argv": ["/bin/sh"], "cwd": base.root.display().to_string(),
               "size": {"cols": 80, "rows": 24}, "keep": true, "no_parent": true,
               "no_notify": true}),
    )["address"]
        .as_str()
        .unwrap()
        .to_owned();
    let foreign_space = json!({"id": "sp-foreign", "name": "theirs", "folder": "", "tabs": [
        {"id": "tb-foreign", "name": "", "root": {"id": "tb-foreign", "type": "row", "children": [
            {"id": "p-foreign", "type": "block", "content": {"terminal": foreign}}]}}]});
    let mut pruned = doc.clone();
    pruned["spaces"][0]["tabs"][0]["root"]["children"]
        .as_array_mut()
        .unwrap()
        .remove(1);
    let spaces = pruned["spaces"].as_array_mut().unwrap();
    spaces.remove(1);
    spaces.push(foreign_space.clone());
    base.write_doc(pruned);

    let mut second = base.start_server();
    base.wait_for_live_panes(4);
    let (revived, _) = base.doc();
    let spaces = revived["spaces"].as_array().unwrap();
    assert_eq!(spaces.len(), 3, "{revived}");
    let (got, saved) = (shape(&revived), shape(&doc));
    assert_eq!(got["spaces"][0], saved["spaces"][0], "block recreated");
    assert_eq!(got["spaces"][1], saved["spaces"][1], "space recreated");
    assert_eq!(
        spaces[2], foreign_space,
        "herdr-app's own space is untouched"
    );
    let live = base.live_addresses();
    assert!(
        addresses(&revived).is_subset(&live),
        "{revived} vs {live:?}"
    );
    assert!(addresses(&revived).is_disjoint(&addresses(&doc)));
    let b_address = revived["spaces"][0]["tabs"][0]["root"]["children"][1]["content"]["terminal"]
        .as_str()
        .unwrap()
        .to_owned();
    let c_address = revived["spaces"][1]["tabs"][0]["root"]["children"][0]["content"]["terminal"]
        .as_str()
        .unwrap()
        .to_owned();
    let space = |index: usize| revived["spaces"][index]["id"].as_str().unwrap().to_owned();
    assert_shell_in(&base, &pane_at(&base, &space(0), &b_address), &b_dir, "b");
    assert_shell_in(&base, &pane_at(&base, &space(1), &c_address), &c_dir, "c");

    base.stop(&mut second);
}

#[test]
fn an_agent_is_resumed_exactly_once_after_stop_and_start() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let dir = base.folder("work");
    let mut first = base.start_server();
    let pane = base.create_workspace(&dir);
    let agent = base.root.join("fake-agent");
    fs::write(&agent, "#!/bin/sh\necho agent-up\nexec sleep 300\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    let resumes = base.root.join("resumes.log");
    base.send(&pane, &agent.display().to_string());
    base.wait_for_pane_text(&pane, "agent-up");
    base.api(
        "pane.report_agent",
        json!({"pane_id": pane, "source": "custom:fake", "agent": "fake", "state": "working",
               "resume_argv": ["sh", "-c",
                   format!("echo resumed >> {}; exec {}", resumes.display(), agent.display())]}),
    );
    // The report reaches session.json before the stop records it.
    wait_for(
        || {
            base.session()["shared_layout"]["panes"]
                .as_object()?
                .values()
                .any(|pane| !pane["agent_resume"].is_null())
                .then_some(())
        },
        "the resume command in session.json",
    );

    base.stop(&mut first);
    wait_for(
        || base.live_addresses().is_empty().then_some(()),
        "server stop to end every terminal",
    );
    assert!(!resumes.exists());

    let mut second = base.start_server();
    wait_for(
        || {
            fs::read_to_string(&resumes)
                .ok()
                .filter(|log| log.contains("resumed"))
        },
        "the agent to be resumed",
    );
    let pane = base.wait_for_live_panes(1).into_keys().next().unwrap();
    base.wait_for_pane_text(&pane, "agent-up");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(fs::read_to_string(&resumes).unwrap(), "resumed\n");

    // A detach and start later, the agent still runs and is not resumed again.
    base.detach(&mut second);
    let mut third = base.start_server();
    base.wait_for_live_panes(1);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(fs::read_to_string(&resumes).unwrap(), "resumed\n");

    base.stop(&mut third);
}

#[test]
fn detach_then_start_revives_and_rewrites_nothing() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let dir = base.folder("d");
    let mut first = base.start_server();
    let pane = base.create_workspace(&dir);
    base.split(&pane, &dir);
    let (doc, version) = base.doc();
    let live = base.live_addresses();
    assert_eq!(live.len(), 2);

    base.detach(&mut first);
    assert!(stop_marker(&base).is_none(), "a detach is not a stop");

    let mut second = base.start_server();
    base.wait_for_live_panes(2);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(base.doc(), (doc, version), "the document is not written");
    assert_eq!(base.live_addresses(), live, "no terminal was started");

    base.stop(&mut second);
}
