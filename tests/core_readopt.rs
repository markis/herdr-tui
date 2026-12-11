//! A restarted server takes back the core terminals its predecessor left running, and a
//! pane whose program core lost gets the fresh shell core starts in its place.
//! These tests need herdr-core and run only with `HERDR_CORE_BACKEND=1`.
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
const SESSION_LABEL: &str = "herdr.session";
const TERMINAL_LABEL: &str = "herdr.terminal";
// Matches core_backend's session for isolated cores.
const CORE_SESSION: &str = "t";

fn core_backend_enabled() -> bool {
    std::env::var("HERDR_CORE_BACKEND").as_deref() == Ok("1")
}

/// One test's directories, shared by every server it starts.
struct Base {
    root: PathBuf,
    config_home: PathBuf,
    runtime_dir: PathBuf,
    socket: PathBuf,
    session_file: PathBuf,
}

impl Base {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        // Core socket paths live under the runtime dir and must stay short.
        let root = PathBuf::from(format!("/tmp/hcr-{}-{nanos:x}", std::process::id()));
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
            "onboarding = false\n[terminal]\ndefault_shell = \"/bin/sh\"\n",
        )
        .unwrap();
        support::register_runtime_dir(&runtime_dir);
        Self {
            socket: runtime_dir.join("herdr.sock"),
            session_file: data_dir.join("session.json"),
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

    /// One JSON-RPC call to this test's isolated core.
    fn core(&self, method: &str, params: Value) -> Value {
        let bin = std::env::var_os("HERDR_CORE_BIN").unwrap_or_else(|| "hc".into());
        let mut child = Command::new(bin)
            .args(["connect", "--session", CORE_SESSION])
            .env("XDG_STATE_HOME", self.runtime_dir.join("hc-state"))
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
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

    fn core_terminals(&self, labels: Value) -> Vec<Value> {
        self.core("terminal.list", json!({"all": true, "labels": labels}))["terminals"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Opens a workspace and waits until its pane's core terminal key is saved.
    fn open_pane(&self) -> (String, String) {
        self.api(
            "workspace.create",
            json!({"cwd": self.root.display().to_string(), "focus": true}),
        );
        let pane_id = first_pane_id(self);
        let key = wait_for(
            || saved_core_terminal(&self.session_file),
            "saved core terminal",
        );
        (pane_id, key)
    }

    fn read_pane(&self, pane_id: &str) -> String {
        let result = self.api(
            "pane.read",
            json!({"pane_id": pane_id, "source": "recent", "lines": 200}),
        );
        result.to_string()
    }

    fn wait_for_pane_text(&self, pane_id: &str, needle: &str) -> String {
        wait_for(
            || {
                let text = self.read_pane(pane_id);
                text.contains(needle).then_some(text)
            },
            needle,
        )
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

    /// Ends this test's core the way a reboot does: kept terminals are parked for the next start.
    fn stop_core(&self) {
        let output = self
            .core_command()
            .args(["server", "stop"])
            .output()
            .unwrap();
        assert!(output.status.success(), "hc server stop: {output:?}");
    }

    /// Kills this test's core holder outright, losing every program it held.
    fn kill_holder(&self) {
        let marker = self
            .root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let listed = Command::new("pgrep")
            .args(["-f", "herdr-core hold"])
            .output()
            .unwrap();
        let mut killed = 0;
        for pid in String::from_utf8_lossy(&listed.stdout).split_whitespace() {
            let command = Command::new("ps")
                .args(["-o", "command=", "-p", pid])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&command.stdout).contains(&marker) {
                let pid: libc::pid_t = pid.parse().unwrap();
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                killed += 1;
            }
        }
        assert!(killed > 0, "no holder found for {marker}");
    }

    /// A fake agent typed by absolute path, and the resume command it reports, which logs
    /// each resume before starting the agent again.
    fn start_fake_agent(&self, pane_id: &str) -> PathBuf {
        let agent = self.root.join("fake-agent");
        fs::write(&agent, "#!/bin/sh\necho fake-agent-up\nexec sleep 300\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
        let resumes = self.root.join("resumes.log");
        self.api(
            "pane.send_text",
            json!({"pane_id": pane_id, "text": format!("{}\r", agent.display())}),
        );
        self.wait_for_pane_text(pane_id, "fake-agent-up");
        self.api(
            "pane.report_agent",
            json!({"pane_id": pane_id, "source": "custom:fake", "agent": "fake", "state": "working",
                   "resume_argv": ["sh", "-c",
                       format!("echo resumed >> {}; exec {}", resumes.display(), agent.display())]}),
        );
        wait_for(
            || {
                let saved = fs::read_to_string(&self.session_file).ok()?;
                saved.contains("agent_resume").then_some(())
            },
            "the resume command to be saved",
        );
        resumes
    }

    fn shell_pid(&self, pane_id: &str) -> Option<u64> {
        find_key(
            &self.api("pane.process_info", json!({"pane_id": pane_id})),
            "shell_pid",
        )
        .and_then(Value::as_u64)
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        support::cleanup_test_base(&self.root);
    }
}

struct Server {
    child: Child,
}

impl Server {
    fn kill_hard(&mut self) {
        let pid = self.child.id();
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        let _ = self.child.wait();
        support::unregister_spawned_herdr_pid(Some(pid));
    }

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
            self.kill_hard();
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

fn first_pane_id(base: &Base) -> String {
    wait_for(
        || {
            find_key(&base.api("pane.list", json!({})), "pane_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        },
        "a pane",
    )
}

fn saved_core_terminal(session_file: &Path) -> Option<String> {
    let saved: Value = serde_json::from_slice(&fs::read(session_file).ok()?).ok()?;
    find_key(&saved, "core_terminal")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn label<'a>(terminal: &'a Value, key: &str) -> Option<&'a str> {
    terminal["labels"][key].as_str()
}

fn is_live(terminal: &Value) -> bool {
    terminal["state"].as_str() != Some("finished")
}

/// The pid printed after `marker-`, skipping the typed `$$` that echoes the command.
fn marker_pid(text: &str) -> Option<u64> {
    text.match_indices("marker-").find_map(|(at, needle)| {
        let digits: String = text[at + needle.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    })
}

fn process_alive(pid: u64) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[test]
fn a_restarted_server_takes_back_the_running_program() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let mut first = base.start_server();
    let (pane_id, key) = base.open_pane();
    base.api(
        "pane.send_text",
        json!({"pane_id": pane_id,
               "text": "exec sh -c 'echo marker-$$; while read l; do echo got-$l-$$; done'\r"}),
    );
    let pid = wait_for(
        || marker_pid(&base.read_pane(&pane_id)),
        "the program's marker",
    );
    assert_eq!(base.shell_pid(&pane_id), Some(pid));

    first.kill_hard();
    assert!(process_alive(pid), "the program outlives a killed server");

    let _second = base.start_server();
    let pane_id = first_pane_id(&base);
    assert_eq!(
        base.shell_pid(&pane_id),
        Some(pid),
        "same program, same pid"
    );
    base.wait_for_pane_text(&pane_id, &format!("marker-{pid}"));
    base.api(
        "pane.send_text",
        json!({"pane_id": pane_id, "text": "hello\r"}),
    );
    base.wait_for_pane_text(&pane_id, &format!("got-hello-{pid}"));
    assert_eq!(
        saved_core_terminal(&base.session_file).as_deref(),
        Some(key.as_str()),
        "the re-adopted pane keeps its key"
    );

    base.api("server.stop", json!({}));
}

#[test]
fn a_restarted_server_removes_only_its_own_finished_records() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let mut first = base.start_server();
    let (_, key) = base.open_pane();
    let session = base
        .core_terminals(json!({TERMINAL_LABEL: key}))
        .first()
        .and_then(|terminal| label(terminal, SESSION_LABEL).map(str::to_owned))
        .expect("the pane's terminal carries the session label");

    let run = |argv: Value, labels: Value| -> String {
        base.core(
            "terminal.run",
            json!({"argv": argv, "labels": labels, "no_parent": true, "no_notify": true,
                   "size": {"cols": 80, "rows": 24}}),
        )["address"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let orphan = run(
        json!(["sleep", "300"]),
        json!({SESSION_LABEL: session, TERMINAL_LABEL: "hk_orphan"}),
    );
    let finished = run(
        json!(["true"]),
        json!({SESSION_LABEL: session, TERMINAL_LABEL: "hk_done"}),
    );
    let other_session = run(
        json!(["sleep", "300"]),
        json!({SESSION_LABEL: "/elsewhere", TERMINAL_LABEL: "hk_other"}),
    );
    let unlabelled = run(json!(["sleep", "300"]), json!({}));
    wait_for(
        || {
            let terminal = base.core("terminal.get", json!({"terminal": finished}));
            (!is_live(&terminal)).then_some(())
        },
        "the short program to finish",
    );

    first.kill_hard();
    let _second = base.start_server();
    wait_for(
        || {
            let left = base.core_terminals(json!({}));
            (!left
                .iter()
                .any(|terminal| terminal["address"].as_str() == Some(finished.as_str())))
            .then_some(())
        },
        "the finished record to be removed",
    );
    let ours = base.core_terminals(json!({SESSION_LABEL: session}));
    assert_eq!(
        ours.len(),
        2,
        "pane terminal and live orphan remain: {ours:?}"
    );
    let pane_terminal = ours
        .iter()
        .find(|terminal| label(terminal, TERMINAL_LABEL) == Some(key.as_str()))
        .expect("the pane's terminal remains");
    assert!(is_live(pane_terminal));
    for address in [&orphan, &other_session, &unlabelled] {
        let terminal = base.core("terminal.get", json!({"terminal": address}));
        assert!(is_live(&terminal), "{address} was touched: {terminal}");
    }

    for address in [&orphan, &other_session, &unlabelled] {
        base.core("terminal.kill", json!({"terminal": address}));
        base.core("terminal.rm", json!({"terminal": address}));
    }
    base.api("server.stop", json!({}));
}

#[test]
fn server_stop_leaves_no_terminal_behind() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let mut server = base.start_server();
    let (_, key) = base.open_pane();
    let session = base
        .core_terminals(json!({TERMINAL_LABEL: key}))
        .first()
        .and_then(|terminal| label(terminal, SESSION_LABEL).map(str::to_owned))
        .expect("the pane's terminal carries the session label");

    base.api("server.stop", json!({}));
    server.wait_for_exit();

    let left = base.core_terminals(json!({SESSION_LABEL: session}));
    assert!(left.is_empty(), "server stop left terminals: {left:?}");
}

fn resume_count(log: &Path) -> usize {
    fs::read_to_string(log)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

fn saved_core_pid(session_file: &Path) -> Option<u64> {
    let saved: Value = serde_json::from_slice(&fs::read(session_file).ok()?).ok()?;
    find_key(&saved, "core_pid").and_then(Value::as_u64)
}

fn pane_ids(base: &Base) -> Vec<String> {
    fn collect(value: &Value, ids: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(id) = map.get("pane_id").and_then(Value::as_str) {
                    ids.push(id.to_owned());
                }
                map.values().for_each(|value| collect(value, ids));
            }
            Value::Array(items) => items.iter().for_each(|value| collect(value, ids)),
            _ => {}
        }
    }
    let mut ids = Vec::new();
    collect(&base.api("pane.list", json!({})), &mut ids);
    ids.sort();
    ids.dedup();
    ids
}

#[test]
fn a_killed_holder_leaves_the_pane_with_a_new_shell() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let _server = base.start_server();
    let (pane_id, key) = base.open_pane();
    let old_pid = wait_for(|| base.shell_pid(&pane_id), "the shell pid");

    base.kill_holder();
    let new_pid = wait_for(
        || base.shell_pid(&pane_id).filter(|pid| *pid != old_pid),
        "a new shell pid",
    );
    assert!(!process_alive(old_pid));
    assert_eq!(pane_ids(&base), vec![pane_id.clone()], "the pane stays");
    base.api(
        "pane.send_text",
        json!({"pane_id": pane_id, "text": "echo new-shell-$((6*7))\r"}),
    );
    base.wait_for_pane_text(&pane_id, "new-shell-42");
    let terminal = base.core_terminals(json!({TERMINAL_LABEL: key}));
    assert_eq!(terminal.len(), 1, "same core terminal: {terminal:?}");
    assert_eq!(terminal[0]["pid"].as_u64(), Some(new_pid));
    wait_for(
        || (saved_core_pid(&base.session_file) == Some(new_pid)).then_some(()),
        "the new pid to be saved",
    );

    base.api("server.stop", json!({}));
}

#[test]
fn a_lost_agent_is_resumed_once_in_the_new_shell() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let _server = base.start_server();
    let (pane_id, _) = base.open_pane();
    let resumes = base.start_fake_agent(&pane_id);
    let old_pid = wait_for(|| base.shell_pid(&pane_id), "the shell pid");

    base.kill_holder();
    wait_for(
        || (resume_count(&resumes) > 0).then_some(()),
        "the resume command to run",
    );
    assert!(base.shell_pid(&pane_id).is_some_and(|pid| pid != old_pid));
    base.wait_for_pane_text(&pane_id, "fake-agent-up");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(resume_count(&resumes), 1, "resumed exactly once");

    base.api("server.stop", json!({}));
}

#[test]
fn after_a_reboot_a_restarted_terminal_is_adopted_and_its_agent_resumed() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let mut first = base.start_server();
    let (pane_id, key) = base.open_pane();
    let resumes = base.start_fake_agent(&pane_id);
    let old_pid = wait_for(|| base.shell_pid(&pane_id), "the shell pid");
    wait_for(
        || (saved_core_pid(&base.session_file) == Some(old_pid)).then_some(()),
        "the shell pid to be saved",
    );

    first.kill_hard();
    base.stop_core();
    assert!(!process_alive(old_pid), "core stop ends the program");

    let _second = base.start_server();
    let pane_id = first_pane_id(&base);
    wait_for(
        || (resume_count(&resumes) > 0).then_some(()),
        "the resume command to run",
    );
    base.wait_for_pane_text(&pane_id, "fake-agent-up");
    assert!(base.shell_pid(&pane_id).is_some_and(|pid| pid != old_pid));
    assert_eq!(
        saved_core_terminal(&base.session_file).as_deref(),
        Some(key.as_str()),
        "the same core terminal was re-adopted"
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(resume_count(&resumes), 1, "resumed exactly once");

    base.api("server.stop", json!({}));
}

#[test]
fn a_restarted_server_does_not_resume_a_program_that_kept_running() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let mut first = base.start_server();
    let (pane_id, _) = base.open_pane();
    let resumes = base.start_fake_agent(&pane_id);
    let pid = wait_for(|| base.shell_pid(&pane_id), "the shell pid");
    wait_for(
        || (saved_core_pid(&base.session_file) == Some(pid)).then_some(()),
        "the shell pid to be saved",
    );

    first.kill_hard();
    let _second = base.start_server();
    let pane_id = first_pane_id(&base);
    assert_eq!(base.shell_pid(&pane_id), Some(pid));
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(resume_count(&resumes), 0, "nothing was resumed");

    base.api("server.stop", json!({}));
}

#[test]
fn a_clean_shell_exit_still_closes_the_pane() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let _server = base.start_server();
    let (pane_id, key) = base.open_pane();
    base.api(
        "pane.split",
        json!({"pane_id": pane_id, "direction": "right"}),
    );
    wait_for(|| (pane_ids(&base).len() == 2).then_some(()), "two panes");

    base.api(
        "pane.send_text",
        json!({"pane_id": pane_id, "text": "exit 0\r"}),
    );
    wait_for(
        || (!pane_ids(&base).contains(&pane_id)).then_some(()),
        "the exited pane to close",
    );
    wait_for(
        || {
            base.core_terminals(json!({TERMINAL_LABEL: key}))
                .is_empty()
                .then_some(())
        },
        "the exited terminal to be removed",
    );
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        base.core_terminals(json!({TERMINAL_LABEL: key})).is_empty(),
        "an exit is final"
    );
    assert_eq!(pane_ids(&base).len(), 1);

    base.api("server.stop", json!({}));
}

#[test]
fn closed_panes_and_a_stopped_server_leave_no_kept_terminal_to_come_back() {
    if !core_backend_enabled() {
        return;
    }
    let base = Base::new();
    let mut server = base.start_server();
    let (pane_id, key) = base.open_pane();
    let session = base
        .core_terminals(json!({TERMINAL_LABEL: key}))
        .first()
        .and_then(|terminal| label(terminal, SESSION_LABEL).map(str::to_owned))
        .expect("the pane's terminal carries the session label");
    base.api(
        "pane.split",
        json!({"pane_id": pane_id, "direction": "right"}),
    );
    wait_for(|| (pane_ids(&base).len() == 2).then_some(()), "two panes");

    base.api("pane.close", json!({"pane_id": pane_id}));
    wait_for(
        || {
            base.core_terminals(json!({TERMINAL_LABEL: key}))
                .is_empty()
                .then_some(())
        },
        "the closed pane's terminal to be removed",
    );
    base.api("server.stop", json!({}));
    server.wait_for_exit();

    // Longer than core's first restart delay for a lost kept terminal.
    std::thread::sleep(Duration::from_secs(3));
    let left = base.core_terminals(json!({SESSION_LABEL: session}));
    assert!(left.is_empty(), "terminals came back: {left:?}");
}
