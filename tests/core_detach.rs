//! `herdr server detach` ends the server but leaves every pane's program running in core, and
//! the next server takes them back. On the PTY backend it is refused and stops nothing.
//! The core tests need herdr-core and run only with `HERDR_CORE_BACKEND=1`.
#![cfg(unix)]

pub mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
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
    fn new(extra_config: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        // Core socket paths live under the runtime dir and must stay short.
        let root = PathBuf::from(format!("/tmp/hcd-{}-{nanos:x}", std::process::id()));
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
            format!("onboarding = false\n[terminal]\ndefault_shell = \"/bin/sh\"\n{extra_config}"),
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

    fn start_server_with(&self, env: &[(&str, &str)]) -> Server {
        let child = self
            .herdr()
            .arg("server")
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        support::register_spawned_herdr_pid(Some(child.id()));
        support::wait_for_socket(&self.socket, WAIT);
        Server { child }
    }

    fn start_server(&self) -> Server {
        self.start_server_with(&[])
    }

    /// `herdr server detach`, run as a user would against this test's server.
    fn cli_detach(&self) -> Output {
        self.herdr().args(["server", "detach"]).output().unwrap()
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

    /// Every terminal in this test's core, live or finished, by address.
    fn core_terminals(&self) -> BTreeMap<String, Value> {
        self.core("terminal.list", json!({"all": true}))["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|terminal| {
                (
                    terminal["address"].as_str().unwrap_or_default().to_owned(),
                    terminal.clone(),
                )
            })
            .collect()
    }

    fn live_terminals(&self) -> BTreeMap<String, Value> {
        self.core_terminals()
            .into_iter()
            .filter(|(_, terminal)| terminal["state"].as_str() != Some("finished"))
            .collect()
    }

    fn panes(&self) -> Vec<Value> {
        self.api("pane.list", json!({}))["panes"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn pane_ids(&self) -> Vec<String> {
        self.panes()
            .iter()
            .filter(|pane| pane["restore_error"].is_null())
            .filter_map(|pane| pane["pane_id"].as_str().map(str::to_owned))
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

    fn shell_pid(&self, pane_id: &str) -> Option<u64> {
        find_key(
            &self.api("pane.process_info", json!({"pane_id": pane_id})),
            "shell_pid",
        )
        .and_then(Value::as_u64)
    }

    /// Pane id → its program's pid, for every pane with a program.
    fn pane_pids(&self) -> BTreeMap<String, u64> {
        self.pane_ids()
            .into_iter()
            .filter_map(|pane_id| {
                let pid = self.shell_pid(&pane_id)?;
                Some((pane_id, pid))
            })
            .collect()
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

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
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

fn process_alive(pid: u64) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// Address → labels, for comparing what core holds before and after a detach.
fn labels_by_address(terminals: &BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    terminals
        .iter()
        .map(|(address, terminal)| (address.clone(), terminal["labels"].clone()))
        .collect()
}

fn sorted_pids(pids: &BTreeMap<String, u64>) -> Vec<u64> {
    let mut pids: Vec<u64> = pids.values().copied().collect();
    pids.sort_unstable();
    pids
}

fn detach(base: &Base, server: &mut Server) {
    let output = base.cli_detach();
    assert!(
        output.status.success(),
        "herdr server detach: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.wait_for_exit();
}

/// Ends the server with `server.stop` and checks no live terminal is left in core.
fn stop_ends_everything(base: &Base, server: &mut Server) {
    base.api("server.stop", json!({}));
    server.wait_for_exit();
    wait_for(
        || base.live_terminals().is_empty().then_some(()),
        "server stop to end every terminal",
    );
}

#[test]
fn detach_then_start_takes_back_every_pane_with_the_same_programs() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new("");
    let mut first = base.start_server();
    base.api(
        "workspace.create",
        json!({"cwd": base.root.display().to_string(), "focus": true}),
    );
    let pane = wait_for(|| base.pane_ids().into_iter().next(), "a pane");
    base.api(
        "pane.send_text",
        json!({"pane_id": pane, "text": "echo early-$((6*7))\r"}),
    );
    base.wait_for_pane_text(&pane, "early-42");

    // A fake agent with a resume command: it never stops, so it must not be resumed.
    let agent = base.root.join("fake-agent");
    fs::write(&agent, "#!/bin/sh\necho agent-up\nexec sleep 300\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    let resumes = base.root.join("resumes.log");
    base.api(
        "pane.split",
        json!({"pane_id": pane, "direction": "right", "focus": false}),
    );
    let agent_pane = wait_for(
        || base.pane_ids().into_iter().find(|id| id != &pane),
        "the agent pane",
    );
    base.api(
        "pane.send_text",
        json!({"pane_id": agent_pane, "text": format!("{}\r", agent.display())}),
    );
    base.wait_for_pane_text(&agent_pane, "agent-up");
    base.api(
        "pane.report_agent",
        json!({"pane_id": agent_pane, "source": "custom:fake", "agent": "fake", "state": "working",
               "resume_argv": ["sh", "-c",
                   format!("echo resumed >> {}; exec {}", resumes.display(), agent.display())]}),
    );

    // A pane made just before detaching comes back too: the detach save is immediate.
    base.api(
        "pane.split",
        json!({"pane_id": pane, "direction": "down", "focus": false}),
    );
    let before = base.live_terminals();
    assert_eq!(before.len(), 3, "{before:?}");
    detach(&base, &mut first);

    let after = base.live_terminals();
    assert_eq!(
        labels_by_address(&after),
        labels_by_address(&before),
        "detach keeps every terminal live with the same labels"
    );
    let core_pids: Vec<u64> = {
        let mut pids: Vec<u64> = after
            .values()
            .filter_map(|terminal| terminal["pid"].as_u64())
            .collect();
        pids.sort_unstable();
        pids
    };
    assert_eq!(core_pids.len(), 3, "{after:?}");
    for pid in &core_pids {
        assert!(process_alive(*pid), "program {pid} outlives the detach");
    }

    let mut second = base.start_server();
    let pids = wait_for(
        || {
            let pids = base.pane_pids();
            (pids.len() == 3).then_some(pids)
        },
        "three panes with programs",
    );
    assert_eq!(sorted_pids(&pids), core_pids, "same programs, same pids");
    let pane = pids
        .keys()
        .find(|id| base.read_pane(id).contains("early-42"))
        .cloned()
        .expect("earlier output is still in its pane");
    base.api(
        "pane.send_text",
        json!({"pane_id": pane, "text": "echo after-$((5+5))\r"}),
    );
    base.wait_for_pane_text(&pane, "after-10");
    assert_eq!(
        labels_by_address(&base.live_terminals()),
        labels_by_address(&before),
        "no terminal was started or relabelled"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !resumes.exists(),
        "a program that never stopped is not resumed"
    );

    stop_ends_everything(&base, &mut second);
    for pid in core_pids {
        wait_for(
            || (!process_alive(pid)).then_some(()),
            "server stop to end the program",
        );
    }
}

/// One space, one tab, two terminals side by side, as herdr-app writes it.
fn layout(first: &str, second: &str) -> Value {
    json!({"spaces": [{
        "id": "s-detach", "name": "app-space", "folder": "/tmp", "color": "teal",
        "tabs": [{"id": "tb-detach", "name": "main", "root": {"id": "tb-detach", "type": "row",
            "children": [
                {"id": "p-one", "type": "block", "content": {"terminal": first}, "title": "first"},
                {"id": "p-two", "type": "block", "content": {"terminal": second}, "title": "second"}
            ]}}]
    }]})
}

#[test]
fn detach_with_a_shared_layout_leaves_the_document_and_its_terminals_alone() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new("[core]\nenabled = true\nshare_layout = true\n");
    let mut first = base.start_server();
    let one = base.run_terminal();
    let two = base.run_terminal();
    base.write_layout(layout(&one, &two));
    let first_pane = wait_for(
        || {
            base.panes()
                .into_iter()
                .find(|pane| pane["label"].as_str() == Some("first"))
                .and_then(|pane| pane["pane_id"].as_str().map(str::to_owned))
        },
        "the first shared pane",
    );
    base.api(
        "pane.send_text",
        json!({"pane_id": first_pane, "text": "echo early-$((6*7))\r"}),
    );
    base.wait_for_pane_text(&first_pane, "early-42");
    // A pane the TUI starts in the shared layout, just before detaching.
    base.api(
        "pane.split",
        json!({"pane_id": first_pane, "direction": "down", "focus": false}),
    );
    let version = base.doc_version();
    let before = base.live_terminals();
    assert_eq!(before.len(), 3, "{before:?}");
    let pids_before = base.pane_pids();
    assert_eq!(pids_before.len(), 3, "{pids_before:?}");

    detach(&base, &mut first);

    // While no herdr server runs, herdr-app still sees the same live terminals and layout.
    assert_eq!(base.doc_version(), version, "detach does not write the doc");
    let between = base.live_terminals();
    assert_eq!(labels_by_address(&between), labels_by_address(&before));
    for pid in pids_before.values() {
        assert!(process_alive(*pid), "program {pid} outlives the detach");
    }
    base.core(
        "terminal.send",
        json!({"terminal": one, "text": "echo between-$((3*3))\r"}),
    );

    let mut second = base.start_server();
    let pids_after = wait_for(
        || {
            let pids = base.pane_pids();
            (pids.len() == 3).then_some(pids)
        },
        "three shared panes with programs",
    );
    assert_eq!(sorted_pids(&pids_after), sorted_pids(&pids_before));
    let first_pane = base
        .panes()
        .into_iter()
        .find(|pane| pane["label"].as_str() == Some("first"))
        .and_then(|pane| pane["pane_id"].as_str().map(str::to_owned))
        .expect("the first shared pane is back");
    base.wait_for_pane_text(&first_pane, "early-42");
    base.wait_for_pane_text(&first_pane, "between-9");
    base.api(
        "pane.send_text",
        json!({"pane_id": first_pane, "text": "echo after-$((5+5))\r"}),
    );
    base.wait_for_pane_text(&first_pane, "after-10");
    assert_eq!(
        base.doc_version(),
        version,
        "taking panes back writes nothing"
    );
    assert_eq!(
        labels_by_address(&base.live_terminals()),
        labels_by_address(&before)
    );

    stop_ends_everything(&base, &mut second);
    assert_eq!(base.doc_version(), version);
}

#[test]
fn detach_is_refused_on_the_pty_backend_and_stops_nothing() {
    let base = Base::new("");
    let mut server = base.start_server_with(&[("HERDR_CORE_BACKEND", "0")]);
    base.api(
        "workspace.create",
        json!({"cwd": base.root.display().to_string(), "focus": true}),
    );
    let pane = wait_for(|| base.pane_ids().into_iter().next(), "a pane");
    let pid = wait_for(|| base.shell_pid(&pane), "the pane's pid");

    let output = base.cli_detach();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("herdr server stop"), "{stderr}");
    assert!(stderr.contains("core backend"), "{stderr}");
    assert!(stderr.contains("nothing was stopped"), "{stderr}");

    let refused = base.api_response("server.detach", json!({}));
    assert_eq!(
        refused["error"]["code"].as_str(),
        Some("detach_unsupported"),
        "{refused}"
    );

    std::thread::sleep(Duration::from_millis(300));
    assert!(server.running(), "the server keeps running");
    assert!(process_alive(pid), "the pane's program keeps running");
    base.api(
        "pane.send_text",
        json!({"pane_id": pane, "text": "echo still-$((2+2))\r"}),
    );
    base.wait_for_pane_text(&pane, "still-4");

    base.api("server.stop", json!({}));
    server.wait_for_exit();
}
