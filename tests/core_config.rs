//! `[core] enabled` selects the pane backend at server start.
#![cfg(unix)]

pub mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(20);
const CORE_ENABLED: &str = "[core]\nenabled = true\n";
const MISSING_HC: &str = "/nonexistent/herdr-core-config-test/hc";
// core_backend's session name for isolated cores.
const CORE_SESSION: &str = "t";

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
        let root = PathBuf::from(format!("/tmp/hcc-{}-{nanos:x}", std::process::id()));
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

    fn command(&self, envs: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr"));
        command
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("HERDR_SOCKET_PATH", &self.socket)
            .env("SHELL", "/bin/sh")
            // These servers share the user's state dir; keep its saved machines out of core.
            .env("HERDR_MACHINE_SYNC", "0")
            // The config alone decides the backend here.
            .env_remove("HERDR_CORE_BACKEND")
            .env_remove("HERDR_CORE_SESSION")
            .env_remove("HERDR_CORE_BIN")
            .env_remove("HERDR_SHARE_LAYOUT")
            .env_remove("HERDR_CORE_REQUIRED")
            .env_remove("HERDR_CORE_STATE_FROM_RUNTIME_DIR")
            .env_remove("HERDR_CLIENT_SOCKET_PATH")
            .env_remove("HERDR_CONFIG_PATH")
            .env_remove("HERDR_STARTUP_CWD")
            .env_remove("HERDR_SESSION")
            .env_remove("HERDR_ENV");
        command.envs(envs.iter().copied());
        command
    }

    fn start_server(&self, envs: &[(&str, &str)]) -> Server {
        let child = self
            .command(envs)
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

    fn backend(&self) -> Value {
        self.api("ping", json!({}))["backend"].clone()
    }

    /// Opens a workspace, runs `echo` in its pane and waits for the output.
    fn echo_in_new_pane(&self, word: &str) {
        self.api(
            "workspace.create",
            json!({"cwd": self.root.display().to_string(), "focus": true}),
        );
        let pane_id = wait_for(
            || {
                find_key(&self.api("pane.list", json!({})), "pane_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            },
            "a pane",
        );
        self.api(
            "pane.send_text",
            json!({"pane_id": pane_id, "text": format!("echo {word}-$((6*7))\r")}),
        );
        let needle = format!("{word}-42");
        wait_for(
            || {
                let text = self
                    .api(
                        "pane.read",
                        json!({"pane_id": pane_id, "source": "recent", "lines": 200}),
                    )
                    .to_string();
                text.contains(&needle).then_some(())
            },
            &needle,
        );
    }

    fn status_server(&self, envs: &[(&str, &str)]) -> String {
        let output = self
            .command(envs)
            .args(["status", "server"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn stop(&self, server: &mut Server) {
        self.api("server.stop", json!({}));
        let deadline = Instant::now() + WAIT;
        while server.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "server did not stop");
            std::thread::sleep(Duration::from_millis(25));
        }
        support::unregister_spawned_herdr_pid(Some(server.child.id()));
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

impl Drop for Server {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        support::unregister_spawned_herdr_pid(Some(self.child.id()));
    }
}

/// Stops the isolated core a test server started under its runtime dir.
struct IsolatedCore {
    hc: PathBuf,
    runtime_dir: PathBuf,
}

impl IsolatedCore {
    fn command(&self) -> Command {
        let mut command = Command::new(&self.hc);
        command
            .env("HC_SESSION", CORE_SESSION)
            .env("XDG_STATE_HOME", self.runtime_dir.join("hc-state"))
            .env("XDG_RUNTIME_DIR", &self.runtime_dir);
        command
    }

    /// Terminals carrying herdr's per-terminal key, live or finished.
    fn herdr_terminals(&self) -> Vec<Value> {
        let mut child = self
            .command()
            .args(["connect", "--session", CORE_SESSION])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "terminal.list",
                             "params": {"all": true}});
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let _ = child.kill();
        let _ = child.wait();
        let response: Value = serde_json::from_str(&line).unwrap();
        response["result"]["terminals"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|terminal| find_key(terminal, "herdr.terminal").is_some())
            .collect()
    }
}

impl Drop for IsolatedCore {
    fn drop(&mut self) {
        let _ = self
            .command()
            .args(["server", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // Holders and the launcher name their socket under this runtime dir.
        let pattern = self.runtime_dir.display().to_string();
        for signal in ["-TERM", "-KILL"] {
            let _ = Command::new("pkill")
                .args([signal, "-f", &pattern])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            std::thread::sleep(Duration::from_millis(500));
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

/// The hc a server would find: `HERDR_CORE_BIN`, `PATH`, then `~/.local/bin`.
fn find_hc() -> Option<PathBuf> {
    if let Some(bin) = std::env::var_os("HERDR_CORE_BIN").filter(|bin| !bin.is_empty()) {
        return Some(PathBuf::from(bin));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("hc"))
        .chain(std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/bin/hc")))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

#[test]
fn enabled_core_with_a_missing_hc_starts_on_ptys_and_warns() {
    let base = Base::new(CORE_ENABLED);
    let envs = [("HERDR_CORE_BIN", MISSING_HC)];
    let mut server = base.start_server(&envs);

    let backend = base.backend();
    assert_eq!(backend["kind"], "pty", "{backend}");
    let warning = backend["warning"].as_str().unwrap_or_default();
    assert!(
        warning.starts_with("herdr-core backend unavailable: ") && warning.contains(MISSING_HC),
        "{warning}"
    );
    base.echo_in_new_pane("pty");

    let status = base.status_server(&envs);
    assert!(status.contains("backend: pty\n"), "{status}");
    assert!(
        status.contains("backend_warning: herdr-core backend unavailable: "),
        "{status}"
    );
    base.stop(&mut server);
}

#[test]
fn enabled_core_with_an_hc_lacking_features_starts_on_ptys_and_warns() {
    let base = Base::new(CORE_ENABLED);
    // Answers hello in framed mode with only one of the features the backend needs.
    let fake_hc = base.root.join("hc");
    fs::write(
        &fake_hc,
        "#!/bin/sh\nread -r _\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"generation\":1,\"version\":\"0.0.1\",\"core\":{},\"framed\":true,\"methods\":[\"hello\"],\"features\":[\"framed\"]}}'\nexec cat >/dev/null\n",
    )
    .unwrap();
    fs::set_permissions(&fake_hc, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_hc = fake_hc.display().to_string();
    let mut server = base.start_server(&[("HERDR_CORE_BIN", fake_hc.as_str())]);

    let backend = base.backend();
    assert_eq!(backend["kind"], "pty", "{backend}");
    let warning = backend["warning"].as_str().unwrap_or_default();
    assert!(
        warning.contains("hc 0.0.1") && warning.contains("lacks attach, events, automatic_input"),
        "{warning}"
    );
    base.echo_in_new_pane("pty");
    base.stop(&mut server);
}

#[test]
fn core_disabled_by_default_runs_on_ptys_without_a_warning() {
    let base = Base::new("");
    let mut server = base.start_server(&[("HERDR_CORE_BIN", MISSING_HC)]);
    assert_eq!(base.backend(), json!({"kind": "pty"}));
    base.stop(&mut server);
}

#[test]
fn enabled_core_with_a_working_hc_runs_panes_on_core() {
    let Some(hc) = find_hc() else {
        eprintln!("skipping: hc not found");
        return;
    };
    let base = Base::new(CORE_ENABLED);
    let core = IsolatedCore {
        hc: hc.clone(),
        runtime_dir: base.runtime_dir.clone(),
    };
    let hc_arg = hc.display().to_string();
    let envs = [
        ("HERDR_CORE_BIN", hc_arg.as_str()),
        ("HERDR_CORE_STATE_FROM_RUNTIME_DIR", "1"),
    ];
    let mut server = base.start_server(&envs);

    let backend = base.backend();
    assert_eq!(backend["kind"], "core", "{backend}");
    assert_eq!(backend["core_session"], CORE_SESSION, "{backend}");
    assert!(
        backend["core_version"]
            .as_str()
            .is_some_and(|version| !version.is_empty()),
        "{backend}"
    );
    base.echo_in_new_pane("core");
    assert_eq!(
        core.herdr_terminals().len(),
        1,
        "the pane runs in a core terminal"
    );

    let status = base.status_server(&envs);
    assert!(status.contains("backend: core\n"), "{status}");
    assert!(status.contains("core_session: t\n"), "{status}");
    base.stop(&mut server);
}

#[test]
fn share_layout_env_overrides_the_config_and_status_reports_build_backend_and_sharing() {
    let Some(hc) = find_hc() else {
        eprintln!("skipping: hc not found");
        return;
    };
    let hc_arg = hc.display().to_string();
    for (config, env_value, shared) in [
        (CORE_ENABLED.to_owned(), "1", true),
        (format!("{CORE_ENABLED}share_layout = true\n"), "0", false),
    ] {
        let base = Base::new(&config);
        let _core = IsolatedCore {
            hc: hc.clone(),
            runtime_dir: base.runtime_dir.clone(),
        };
        let envs = [
            ("HERDR_CORE_BIN", hc_arg.as_str()),
            ("HERDR_CORE_STATE_FROM_RUNTIME_DIR", "1"),
            ("HERDR_SHARE_LAYOUT", env_value),
        ];
        let mut server = base.start_server(&envs);

        let capabilities = base.api("ping", json!({}))["capabilities"].clone();
        assert_eq!(capabilities["core_backend"], true, "{capabilities}");
        assert_eq!(capabilities["shared_layout"], shared, "{capabilities}");
        assert_eq!(capabilities["build"]["fork"], "herdr-tui", "{capabilities}");
        assert!(
            capabilities["build"]["commit"]
                .as_str()
                .is_some_and(|commit| !commit.is_empty()),
            "{capabilities}"
        );
        let status = base.status_server(&envs);
        assert!(status.contains("build: herdr-tui "), "{status}");
        assert!(
            status.contains(if shared {
                "shared_layout: on\n"
            } else {
                "shared_layout: off\n"
            }),
            "{status}"
        );
        base.stop(&mut server);
    }
}

#[test]
fn a_server_that_requires_core_refuses_to_start_on_ptys() {
    let base = Base::new("");
    let output = base
        .command(&[
            ("HERDR_CORE_BACKEND", "1"),
            ("HERDR_CORE_REQUIRED", "1"),
            ("HERDR_CORE_BIN", MISSING_HC),
        ])
        .arg("server")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("HERDR_CORE_REQUIRED is set, so it did not start on local PTYs")
            && stderr.contains(MISSING_HC),
        "{stderr}"
    );
    assert!(!base.socket.exists(), "no API socket may be left behind");
}
