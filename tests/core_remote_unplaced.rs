//! `herdr --machine <m> terminal unplaced` and `terminal place` reach the remote machine's own
//! server. Two isolated cores: one under the local herdr server, one under a "remote" herdr
//! server in another HOME. herdr's saved-machine bridge reaches the remote through a fake `ssh`
//! that runs the remote command in that HOME. Runs only with `HERDR_CORE_BACKEND=1`.
#![cfg(unix)]

pub mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(30);
// Matches core_backend's session for isolated cores.
const CORE_SESSION: &str = "t";
const PROFILE_ID: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn core_backend_enabled() -> bool {
    std::env::var("HERDR_CORE_BACKEND").as_deref() == Ok("1")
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

fn app_dir() -> &'static str {
    if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    }
}

/// One machine's directories: its own HOME, config, state and runtime dir (and so its own core).
struct Machine {
    home: PathBuf,
}

impl Machine {
    fn new(home: PathBuf) -> Self {
        for dir in ["c", "s", "runtime", "bin"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let data = home.join("c").join(app_dir());
        fs::create_dir_all(&data).unwrap();
        fs::write(
            data.join("config.toml"),
            "onboarding = false\n[terminal]\ndefault_shell = \"/bin/sh\"\n\
             [core]\nenabled = true\nshare_layout = true\n",
        )
        .unwrap();
        support::register_runtime_dir(&home.join("runtime"));
        Self { home }
    }

    fn runtime(&self) -> PathBuf {
        self.home.join("runtime")
    }

    /// The environment herdr runs with on this machine, nothing inherited.
    fn env(&self, command: &mut Command, hc: &Path) {
        command
            .env_clear()
            .env("HOME", &self.home)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.home.join("bin").display()),
            )
            .env("XDG_CONFIG_HOME", self.home.join("c"))
            .env("XDG_STATE_HOME", self.home.join("s"))
            .env("XDG_RUNTIME_DIR", self.runtime())
            .env("HERDR_CORE_BACKEND", "1")
            .env("HERDR_SHARE_LAYOUT", "1")
            .env("HERDR_CORE_STATE_FROM_RUNTIME_DIR", "1")
            .env("HERDR_CORE_BIN", hc)
            .env("HERDR_MACHINE_SYNC", "0")
            .env("SHELL", "/bin/sh");
    }

    /// One JSON-RPC call to this machine's isolated core, as `hc` or herdr-app makes it.
    fn core(&self, hc: &Path, method: &str, params: Value) -> Value {
        let mut child = Command::new(hc)
            .env("HC_SESSION", CORE_SESSION)
            .env("XDG_STATE_HOME", self.runtime().join("hc-state"))
            .env("XDG_RUNTIME_DIR", self.runtime())
            .args(["connect", "--session", CORE_SESSION])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let _ = child.kill();
        let _ = child.wait();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    fn stop_core(&self, hc: &Path) {
        let _ = Command::new(hc)
            .env("HC_SESSION", CORE_SESSION)
            .env("XDG_STATE_HOME", self.runtime().join("hc-state"))
            .env("XDG_RUNTIME_DIR", self.runtime())
            .args(["server", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct Pair {
    root: PathBuf,
    hc: PathBuf,
    local: Machine,
    remote: Machine,
    servers: Vec<Child>,
}

impl Pair {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        // Core and herdr socket paths live under the runtime dirs and must stay short.
        let root = PathBuf::from(format!("/tmp/hcp-{}-{nanos:x}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let hc = hc_bin();
        let local = Machine::new(root.join("a"));
        let remote = Machine::new(root.join("b"));

        // The fork's own install path on the remote, which the bridge looks for first.
        let fork = remote.home.join(".local/share/herdr-tui/bin");
        fs::create_dir_all(&fork).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_herdr"), fork.join("herdr")).unwrap();

        // The local `ssh`: config queries and control commands succeed, everything else runs
        // the remote command as the remote machine would, with its stdin.
        let script = format!(
            "#!/bin/sh\nfor arg do last=$arg; done\n\
             case \" $* \" in *' -G '*) echo 'controlpath none'; exit 0 ;; *' -O '*) exit 0 ;; esac\n\
             exec env -i HOME={b} PATH={b}/bin:/usr/bin:/bin XDG_CONFIG_HOME={b}/c \
             XDG_STATE_HOME={b}/s XDG_RUNTIME_DIR={b}/runtime HERDR_CORE_STATE_FROM_RUNTIME_DIR=1 \
             HERDR_CORE_BIN='{hc}' HERDR_MACHINE_SYNC=0 SHELL=/bin/sh /bin/sh -c \"$last\"\n",
            b = remote.home.display(),
            hc = hc.display(),
        );
        let ssh = local.home.join("bin/ssh");
        fs::write(&ssh, script).unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();

        let client = local.home.join("s").join(app_dir()).join("client");
        fs::create_dir_all(&client).unwrap();
        fs::write(
            client.join("endpoints.json"),
            serde_json::to_vec(&json!({"version": 2, "ssh": [{
                "id": PROFILE_ID, "label": "box", "target": "box",
                "session": "default", "enabled": true}]}))
            .unwrap(),
        )
        .unwrap();
        Self {
            root,
            hc,
            local,
            remote,
            servers: Vec::new(),
        }
    }

    fn herdr(&self, machine: &Machine, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr"));
        machine.env(&mut command, &self.hc);
        command.args(args).stdin(Stdio::null());
        command
    }

    fn run(&self, machine: &Machine, args: &[&str]) -> Output {
        self.herdr(machine, args).output().unwrap()
    }

    fn start_server(&mut self, which: fn(&Self) -> &Machine) {
        let machine = which(self);
        let child = self
            .herdr(machine, &["server"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        support::register_spawned_herdr_pid(Some(child.id()));
        self.servers.push(child);
        let machine = which(self);
        wait_for(
            || {
                let status = self.run(machine, &["status", "server", "--json"]);
                let status: Value = serde_json::from_slice(&status.stdout).ok()?;
                (status["running"] == true).then_some(())
            },
            "the herdr server",
        );
    }

    /// The addresses `herdr [--machine box] terminal unplaced` prints.
    fn unplaced(&self, args: &[&str]) -> Vec<String> {
        let output = self.run(&self.local, args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split('\t').next().map(str::to_owned))
            .collect()
    }

    fn remote_doc_addresses(&self) -> Vec<String> {
        let doc = self
            .remote
            .core(&self.hc, "doc.get", json!({"name": "herdr-app"}));
        let mut out = Vec::new();
        collect_addresses(&doc["value"], &mut out);
        out
    }
}

fn collect_addresses(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Object(map) => {
            if let Some(address) = map
                .get("content")
                .and_then(|content| content.get("terminal"))
                .and_then(Value::as_str)
            {
                out.push(address.to_owned());
            }
            map.values().for_each(|value| collect_addresses(value, out));
        }
        Value::Array(items) => items.iter().for_each(|value| collect_addresses(value, out)),
        _ => {}
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        for child in &mut self.servers {
            let pid = child.id();
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            let _ = child.wait();
            support::unregister_spawned_herdr_pid(Some(pid));
        }
        self.local.stop_core(&self.hc);
        self.remote.stop_core(&self.hc);
        support::cleanup_test_base(&self.root);
    }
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

#[test]
fn a_terminal_started_on_the_remote_core_is_listed_and_placed_through_machine() {
    if !core_backend_enabled() {
        return;
    }
    let mut pair = Pair::new();
    pair.start_server(|pair| &pair.local);
    pair.start_server(|pair| &pair.remote);
    // Placing needs a tab to split: make one on the remote through the same route.
    let output = pair.run(&pair.local, &["--machine", "box", "workspace", "create"]);
    assert!(output.status.success(), "{output:?}");
    let shown = pair.remote_doc_addresses();
    assert_eq!(
        shown.len(),
        1,
        "the remote layout has the new pane: {shown:?}"
    );

    let terminal = pair.remote.core(
        &pair.hc,
        "terminal.run",
        json!({"argv": ["/bin/sh", "-c", "echo remote-unplaced; exec /bin/sh"],
               "cwd": pair.root.display().to_string(), "size": {"cols": 80, "rows": 24},
               "no_parent": true, "no_notify": true, "labels": {}}),
    );
    let address = terminal["address"].as_str().unwrap().to_owned();

    let listed = wait_for(
        || {
            let listed = pair.unplaced(&["--machine", "box", "terminal", "unplaced"]);
            listed.contains(&address).then_some(listed)
        },
        "the remote terminal in `--machine box terminal unplaced`",
    );
    assert!(listed.contains(&address));
    assert!(
        !pair.unplaced(&["terminal", "unplaced"]).contains(&address),
        "the local machine does not list the remote terminal"
    );

    let output = pair.run(
        &pair.local,
        &["--machine", "box", "terminal", "place", &address, "--focus"],
    );
    assert!(output.status.success(), "{output:?}");
    let placed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(placed["result"]["pane"]["pane_id"].is_string(), "{placed}");

    assert!(
        pair.remote_doc_addresses().contains(&address),
        "placed in the remote machine's own layout"
    );
    wait_for(
        || {
            (!pair
                .unplaced(&["--machine", "box", "terminal", "unplaced"])
                .contains(&address))
            .then_some(())
        },
        "the placed terminal leaving the remote list",
    );

    // A machine herdr only knows from core's list is refused by name with the reason.
    let catalog_path = pair
        .local
        .home
        .join("s")
        .join(app_dir())
        .join("client/endpoints.json");
    let mut catalog: Value = serde_json::from_slice(&fs::read(&catalog_path).unwrap()).unwrap();
    catalog["core_only"] = json!([{"id": "a0a1a2a3a4a5a6a7a8a9aaabacadaeaf", "core_id": "m4",
        "name": "wsl", "reach": "via"}]);
    fs::write(&catalog_path, serde_json::to_vec(&catalog).unwrap()).unwrap();
    let output = pair.run(&pair.local, &["--machine", "wsl", "terminal", "unplaced"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot attach") && stderr.contains("--via"),
        "{stderr}"
    );
}
