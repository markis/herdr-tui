//! `herdr machine` against herdr-core's machine list. One isolated core plays the local machine;
//! a second isolated core plays the remote, reached through a fake `ssh` given to the first core
//! as `HC_SSH`, the way herdr-core's own tests join two cores. herdr's own SSH bridge gets a fake
//! `ssh` that cannot connect, so herdr's setup step fails and nothing real is contacted.
//! Runs only with `HERDR_CORE_BACKEND=1`.
#![cfg(unix)]

pub mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

const WAIT: Duration = Duration::from_secs(30);
// Matches core_backend's session for isolated cores.
const LOCAL_CORE_SESSION: &str = "t";
const REMOTE_SESSION: &str = "rs";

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

struct Machines {
    root: PathBuf,
    remote: PathBuf,
    hc: PathBuf,
    server: Option<Child>,
}

impl Machines {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        // Core socket paths live under the runtime dirs and must stay short.
        let root = PathBuf::from(format!("/tmp/hcm-{}-{nanos:x}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let remote = root.join("b");
        for dir in [
            root.join("c"),
            root.join("s"),
            root.join("runtime"),
            root.join("bin"),
            root.join("hcbin"),
            remote.join("run"),
            remote.join("hc-state"),
            remote.join("config"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let data_dir = root.join("c").join(if cfg!(debug_assertions) {
            "herdr-dev"
        } else {
            "herdr"
        });
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(
            data_dir.join("config.toml"),
            "onboarding = false\n[terminal]\ndefault_shell = \"/bin/sh\"\n[core]\nenabled = true\n",
        )
        .unwrap();
        let hc = hc_bin();
        // The remote line runs `herdr-core connect` found on that machine's PATH.
        std::os::unix::fs::symlink(&hc, root.join("hcbin/herdr-core")).unwrap();
        write_script(
            &root.join("core-ssh"),
            &format!(
                "#!/bin/sh\ntarget=$1; shift\ncase \"$target\" in\n  *box*) exec env -i HOME={r} PATH={bin}:/usr/bin:/bin \
                 XDG_RUNTIME_DIR={r}/run XDG_STATE_HOME={r}/hc-state XDG_CONFIG_HOME={r}/config sh -c \"$*\" ;;\n  \
                 *) echo \"ssh: Could not resolve hostname $target\" >&2; exit 255 ;;\nesac\n",
                r = remote.display(),
                bin = root.join("hcbin").display(),
            ),
        );
        // herdr's own SSH bridge never connects in this test.
        write_script(
            &root.join("bin/ssh"),
            "#!/bin/sh\necho 'ssh: connect to host box port 22: Connection refused' >&2\nexit 255\n",
        );
        support::register_runtime_dir(&root.join("runtime"));
        Self {
            root,
            remote,
            hc,
            server: None,
        }
    }

    fn herdr(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_herdr"));
        command
            .args(args)
            .env("HOME", &self.root)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env("XDG_CONFIG_HOME", self.root.join("c"))
            .env("XDG_STATE_HOME", self.root.join("s"))
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            .env("HERDR_SOCKET_PATH", self.root.join("runtime/herdr.sock"))
            .env(
                "HERDR_CLIENT_SOCKET_PATH",
                self.root.join("runtime/herdr-client.sock"),
            )
            .env("HERDR_CORE_BACKEND", "1")
            .env("HERDR_CORE_STATE_FROM_RUNTIME_DIR", "1")
            .env("HERDR_CORE_BIN", &self.hc)
            .env("HERDR_MACHINE_SYNC", "1")
            .env("HC_SSH", self.root.join("core-ssh"))
            .env("SHELL", "/bin/sh")
            .env_remove("HERDR_CORE_SESSION")
            .env_remove("HERDR_CONFIG_PATH")
            .env_remove("HERDR_SESSION")
            .env_remove("HERDR_ENV")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.herdr(args).output().unwrap()
    }

    /// `hc` on the local core, as another core client (herdr-app, a user) would use it.
    fn local_hc(&self, args: &[&str]) -> Value {
        let output = Command::new(&self.hc)
            .args(args)
            .env("HC_SESSION", LOCAL_CORE_SESSION)
            .env("XDG_STATE_HOME", self.root.join("runtime/hc-state"))
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            .env("HC_SSH", self.root.join("core-ssh"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "hc {args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn core_machines(&self) -> Vec<Value> {
        self.local_hc(&["--json", "machine", "ls"])["machines"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn catalog(&self) -> Value {
        let app = if cfg!(debug_assertions) {
            "herdr-dev"
        } else {
            "herdr"
        };
        let path = self.root.join("s").join(app).join("client/endpoints.json");
        fs::read(path)
            .map(|content| serde_json::from_slice(&content).unwrap())
            .unwrap_or(Value::Null)
    }

    fn start_server(&mut self) {
        let child = self
            .herdr(&["server"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        support::register_spawned_herdr_pid(Some(child.id()));
        support::wait_for_socket(&self.root.join("runtime/herdr.sock"), WAIT);
        self.server = Some(child);
    }

    fn stop_remote_core(&self) {
        let _ = Command::new(&self.hc)
            .args(["server", "stop"])
            .env_clear()
            .env("HOME", &self.remote)
            .env("PATH", "/usr/bin:/bin")
            .env("HC_SESSION", REMOTE_SESSION)
            .env("XDG_RUNTIME_DIR", self.remote.join("run"))
            .env("XDG_STATE_HOME", self.remote.join("hc-state"))
            .env("XDG_CONFIG_HOME", self.remote.join("config"))
            .output();
    }
}

impl Drop for Machines {
    fn drop(&mut self) {
        let _ = self.run(&["server", "stop"]);
        if let Some(mut child) = self.server.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
            support::unregister_spawned_herdr_pid(Some(child.id()));
        }
        let _ = Command::new(&self.hc)
            .args(["server", "stop"])
            .env("HC_SESSION", LOCAL_CORE_SESSION)
            .env("XDG_STATE_HOME", self.root.join("runtime/hc-state"))
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            .output();
        self.stop_remote_core();
        support::unregister_runtime_dir(&self.root.join("runtime"));
        let _ = fs::remove_dir_all(&self.root);
    }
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

fn list_rows(machines: &Machines) -> Vec<Value> {
    let output = machines.run(&["machine", "list", "--json"]);
    assert!(output.status.success(), "{}", text(&output));
    serde_json::from_slice::<Value>(&output.stdout)
        .unwrap()
        .as_array()
        .cloned()
        .unwrap()
}

#[test]
fn herdr_machine_commands_follow_the_core_machine_list() {
    if !core_backend_enabled() {
        return;
    }
    let mut machines = Machines::new();
    machines.start_server();

    // Add: core first, then herdr's setup, which cannot reach the fake remote.
    let added = machines.run(&["machine", "add", "box", "--remote-session", REMOTE_SESSION]);
    assert_eq!(added.status.code(), Some(1), "{}", text(&added));
    assert!(
        String::from_utf8_lossy(&added.stderr).contains("herdr-core keeps machine box-rs"),
        "{}",
        text(&added)
    );
    let core = machines.core_machines();
    assert_eq!(core.len(), 1, "{core:?}");
    assert_eq!(
        (&core[0]["name"], &core[0]["target"], &core[0]["session"]),
        (
            &Value::from("box-rs"),
            &Value::from("box"),
            &Value::from(REMOTE_SESSION)
        )
    );
    let core_id = core[0]["id"].clone();
    let catalog = machines.catalog();
    assert_eq!(catalog["version"], 2, "{catalog}");
    let profile = catalog["ssh"][0].clone();
    let profile_id = profile["id"].as_str().unwrap().to_owned();
    assert_eq!(profile["core"]["id"], core_id, "{catalog}");
    assert_eq!(profile["session"], REMOTE_SESSION);
    assert_eq!(
        (&profile["enabled"], &profile["needs_setup"]),
        (&Value::Bool(false), &Value::Bool(true))
    );
    assert!(profile["setup_error"]
        .as_str()
        .unwrap()
        .contains("Connection refused"));

    let rows = list_rows(&machines);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"].as_str(), Some(profile_id.as_str()));
    assert_eq!(rows[0]["herdr"], "not set up");
    assert!(rows[0]["state"].is_string(), "{rows:?}");

    // Enable and disable are herdr's alone.
    let enable = machines.run(&["machine", "enable", &profile_id]);
    assert_eq!(enable.status.code(), Some(1), "{}", text(&enable));
    let disable = machines.run(&["machine", "disable", &profile_id]);
    assert!(disable.status.success(), "{}", text(&disable));
    assert_eq!(machines.core_machines()[0]["name"], "box-rs");

    // Rename goes through core, and the label follows core's name.
    let renamed = machines.run(&["machine", "rename", &profile_id, "--label", "vps"]);
    assert!(renamed.status.success(), "{}", text(&renamed));
    assert_eq!(machines.core_machines()[0]["name"], "vps");
    let catalog = machines.catalog();
    assert_eq!(catalog["ssh"][0]["label"], "vps");
    assert_eq!(catalog["ssh"][0]["core"]["name"], "vps");
    assert_eq!(catalog["ssh"][0]["id"].as_str(), Some(profile_id.as_str()));

    // --herdr-only keeps the core machine.
    let forgot = machines.run(&["machine", "remove", &profile_id, "--herdr-only"]);
    assert!(forgot.status.success(), "{}", text(&forgot));
    assert_eq!(machines.core_machines().len(), 1);

    let removed = machines.run(&["machine", "remove", &profile_id]);
    assert!(removed.status.success(), "{}", text(&removed));
    assert!(machines.core_machines().is_empty());
    assert!(machines.catalog()["ssh"]
        .as_array()
        .is_none_or(|profiles| profiles.is_empty()));

    // A machine added with hc appears in herdr's list, and the server saves it as not set up.
    machines.local_hc(&[
        "--json",
        "machine",
        "add",
        "box",
        "--name",
        "app-box",
        "--session",
        REMOTE_SESSION,
    ]);
    let rows = list_rows(&machines);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["label"], "app-box");
    assert_eq!(rows[0]["herdr"], "not set up");
    let saved = wait_for(
        || {
            let catalog = machines.catalog();
            let profile = catalog["ssh"].get(0)?.clone();
            (profile["label"] == "app-box").then_some(profile)
        },
        "the server to save the machine added with hc",
    );
    assert_eq!(saved["needs_setup"], true);
    assert_eq!(saved["enabled"], false);

    // Removed with hc, it leaves the saved list too.
    machines.local_hc(&["--json", "machine", "rm", "app-box"]);
    wait_for(
        || {
            machines.catalog()["ssh"]
                .as_array()
                .is_some_and(|profiles| profiles.is_empty())
                .then_some(())
        },
        "the server to drop the machine removed with hc",
    );
}
