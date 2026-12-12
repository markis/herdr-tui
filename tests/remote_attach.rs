#![cfg(unix)]

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CHECK_NOTICE: &str = "# Tailscale SSH requires an additional check.";
const CHECK_URL: &str = "# To authenticate, visit: https://login.tailscale.com/a/test";
const LATER_FAILURE: &str = "ssh: later setup probe failed";

struct TestCleanup {
    temp_dir: PathBuf,
    child: Option<Child>,
    reader: Option<thread::JoinHandle<()>>,
}

impl Drop for TestCleanup {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // The child leads a private process group and has not been reaped.
            // Kill its fake SSH descendants too, not just the Herdr launcher.
            // SAFETY: the negative PID targets only this test's process group.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for fake ssh");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn ssh_check_message_is_visible_while_authentication_waits() {
    check_authentication_output(false);
    check_authentication_output(true);
}

fn check_authentication_output(framed_shell: bool) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_nanos();
    let temp_dir = std::env::temp_dir().join(format!(
        "herdr-remote-auth-test-{}-{nonce}",
        std::process::id()
    ));
    let mut cleanup = TestCleanup {
        temp_dir: temp_dir.clone(),
        child: None,
        reader: None,
    };
    fs::create_dir_all(&temp_dir).expect("create test directory");

    let started_path = temp_dir.join("ssh-started");
    let approval_path = temp_dir.join("ssh-approved");
    let advanced_path = temp_dir.join("ssh-advanced");
    let first_done_path = temp_dir.join("ssh-first-done");
    let ssh_path = temp_dir.join("ssh");
    fs::write(
        &ssh_path,
        format!(
            r#"#!/bin/sh
case "$*" in
    *powershell.exe*) exit 1 ;;
esac
authenticate() {{
    : > "$FAKE_SSH_STARTED"
    printf '/bin/sh: expected probe noise\n%s\n%s' '{CHECK_NOTICE}' '{CHECK_URL}' >&2
    while [ ! -e "$FAKE_SSH_APPROVED" ]; do
        /bin/sleep 0.01
    done
}}
if [ ! -e "$FAKE_SSH_FIRST_DONE" ]; then
    : > "$FAKE_SSH_FIRST_DONE"
    if [ "$FAKE_SSH_FRAMED" = 0 ]; then authenticate; fi
    /bin/cat >/dev/null
    printf 'login banner\nherdr-remote-output-ready:1\nLinux\nx86_64\n'
    exit 0
fi
if [ "$FAKE_SSH_FRAMED" = 1 ] && [ ! -e "$FAKE_SSH_STARTED" ]; then
    authenticate
fi
/bin/cat >/dev/null
: > "$FAKE_SSH_ADVANCED"
printf '\n%s\n' '{LATER_FAILURE}' >&2
exit 255
"#
        ),
    )
    .expect("write fake ssh");
    fs::set_permissions(&ssh_path, fs::Permissions::from_mode(0o755))
        .expect("make fake ssh executable");

    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{inherited_path}", temp_dir.display());
    let child = Command::new(env!("CARGO_BIN_EXE_herdr"))
        .args(["--remote", "check-host"])
        .env("PATH", path)
        .env("FAKE_SSH_FRAMED", if framed_shell { "1" } else { "0" })
        .env("FAKE_SSH_STARTED", &started_path)
        .env("FAKE_SSH_APPROVED", &approval_path)
        .env("FAKE_SSH_ADVANCED", &advanced_path)
        .env("FAKE_SSH_FIRST_DONE", &first_done_path)
        .env("HERDR_CONFIG_PATH", temp_dir.join("config.toml"))
        .env_remove("HERDR_ENV")
        .env_remove("HERDR_SESSION")
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_CLIENT_SOCKET_PATH")
        .env_remove("HERDR_REMOTE_BINARY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .expect("start remote attach");

    cleanup.child = Some(child);
    let child = cleanup.child.as_mut().expect("registered child");
    let mut stderr = child.stderr.take().expect("remote attach stderr");
    let (line_tx, line_rx) = mpsc::channel();
    cleanup.reader = Some(thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(len) = stderr.read(&mut buffer) {
            if len == 0 || line_tx.send(buffer[..len].to_vec()).is_err() {
                break;
            }
        }
    }));

    wait_for_file(&started_path, Duration::from_secs(2));
    let mut before_approval = Vec::new();
    while !String::from_utf8_lossy(&before_approval).contains(CHECK_URL) {
        match line_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(bytes) => before_approval.extend(bytes),
            Err(_) => break,
        }
    }
    fs::write(&approval_path, b"approved").expect("release fake ssh approval");
    wait_for_file(&advanced_path, Duration::from_secs(2));

    let status = child.wait().expect("wait for remote attach");
    cleanup.child = None;
    cleanup
        .reader
        .take()
        .expect("registered stderr reader")
        .join()
        .expect("join stderr reader");
    let later_bytes = line_rx.try_iter().flatten().collect::<Vec<_>>();
    let later_lines = String::from_utf8_lossy(&later_bytes);

    let before_approval = String::from_utf8_lossy(&before_approval);
    assert!(before_approval.contains(CHECK_NOTICE), "{before_approval}");
    assert!(
        before_approval.contains(CHECK_URL),
        "partial prompt was hidden: {before_approval}"
    );
    assert!(
        later_lines.contains(LATER_FAILURE),
        "later SSH stderr should also be visible: {later_lines:?}"
    );
    assert!(
        later_lines.lines().any(|line| {
            line.contains("error: remote binary discovery failed") && line.contains(LATER_FAILURE)
        }),
        "failed SSH stderr should remain in the contextual error: {later_lines:?}"
    );
    assert!(!status.success());
}

// A remote with a `herdr` on PATH and a server for session `default`. Every action is recorded;
// the bridge itself always fails, so no client ever attaches.
const READINESS_SSH: &str = r#"#!/bin/sh
for arg do last=$arg; done
case "$*" in
    *powershell.exe*) exit 1 ;;
esac
if [ "$last" = 'command -v herdr' ]; then echo /home/remote/.local/bin/herdr; exit 0; fi
case "$last" in
    'tee '*) cat >/dev/null; exit 0 ;;
    *'herdr-remote-output-ready:1'*) script=$last ;;
    *) script=$(cat) ;;
esac
printf '\n%s\n' 'herdr-remote-output-ready:1'
caps='"live_handoff":false,"detached_server_daemon":true,"endpoint_protocol_generation":1,"surface_interest":true,"health_check":true'
case "$script" in
    *'uname -s'*) uname -s; uname -m ;;
    *'version='*) echo /home/remote/.local/bin/herdr ;;
    *'status client --json'*)
        case "$script" in
            *'.local/share/herdr-tui/bin/herdr'*) [ -f "$FAKE_ROOT/installed" ] || exit 1 ;;
        esac
        if [ "$FAKE_BINARY" = upstream ]; then
            echo '{"version":"0.9.5","protocol":22,"endpoint_protocol_generation":1,"endpoint_capabilities":["surface_interest","presentation_effects_fence","health_check"],"remote_host_bridge":true}'
        elif [ "$FAKE_BINARY" = stale ]; then
            printf '%s\n' "$FAKE_CLIENT_STATUS" | sed 's/"commit":"[^"]*"/"commit":"0000stale000"/'
        else
            printf '%s\n' "$FAKE_CLIENT_STATUS"
        fi ;;
    *'status server --json'*)
        if [ "$FAKE_SERVER" = upstream ]; then
            echo "{\"running\":true,\"version\":\"0.9.5\",\"capabilities\":{$caps}}"
        elif [ "$FAKE_SERVER" = fork-starting ] && [ ! -f "$FAKE_ROOT/sharing-decided" ]; then
            touch "$FAKE_ROOT/sharing-decided"; echo starting >>"$FAKE_ROOT/probes"
            echo "{\"running\":true,\"version\":\"0.9.5\",\"capabilities\":{$caps,\"build\":{\"fork\":\"herdr-tui\",\"commit\":\"0000stale000\"},\"core_backend\":true},\"backend\":{\"kind\":\"core\",\"core_session\":\"default\"}}"
        else
            echo decided >>"$FAKE_ROOT/probes"
            echo "{\"running\":true,\"version\":\"0.9.5\",\"capabilities\":{$caps,\"build\":{\"fork\":\"herdr-tui\",\"commit\":\"0000stale000\"},\"core_backend\":true,\"shared_layout\":true},\"backend\":{\"kind\":\"core\",\"core_session\":\"default\"}}"
        fi ;;
    *'server stop'*) echo stop >>"$FAKE_ROOT/actions" ;;
    *'server detach'*) echo detach >>"$FAKE_ROOT/actions" ;;
    *'remote-client-bridge'*)
        printf '%s\n' "$script" >"$FAKE_ROOT/start-command"
        echo start >>"$FAKE_ROOT/actions"; echo 'test bridge failure' >&2; exit 1 ;;
    *'mkdir -p'*) echo install >>"$FAKE_ROOT/actions"; printf '/fake/tmp\000/fake/herdr\000' ;;
    *'chmod 755'*) touch "$FAKE_ROOT/installed" ;;
    *'command -v herdr'*) echo /home/remote/.local/bin/herdr ;;
    *) echo "unexpected fake SSH script: $script" >&2; exit 1 ;;
esac
"#;

struct ReadinessRun {
    output: String,
    actions: String,
    start_command: String,
    probes: String,
    success: bool,
}

/// Runs `herdr --remote fake-host` in a terminal whose stdin is not one, so the client can start
/// but nothing on the host may be changed without approval.
fn remote_readiness(binary: &str, server: &str) -> ReadinessRun {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after Unix epoch")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "herdr-remote-ready-{}-{binary}-{server}-{nonce}",
        std::process::id()
    ));
    let cleanup = TestCleanup {
        temp_dir: root.clone(),
        child: None,
        reader: None,
    };
    let app = if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    };
    fs::create_dir_all(root.join("bin")).expect("create fake bin");
    fs::create_dir_all(root.join("config").join(app)).expect("create config");
    fs::write(
        root.join("config").join(app).join("config.toml"),
        "onboarding = false\n[remote]\nmanage_ssh_config = false\n",
    )
    .expect("write config");
    fs::write(root.join("bin/ssh"), READINESS_SSH).expect("write fake ssh");
    fs::set_permissions(root.join("bin/ssh"), fs::Permissions::from_mode(0o755))
        .expect("make fake ssh executable");
    let client_status = Command::new(env!("CARGO_BIN_EXE_herdr"))
        .args(["status", "client", "--json"])
        .output()
        .expect("read local client status");
    let mut command = portable_pty::CommandBuilder::new("/bin/sh");
    command.args(["-c", "exec \"$@\" </dev/null", "sh"]);
    command.args([env!("CARGO_BIN_EXE_herdr"), "--remote", "fake-host"]);
    command.env_clear();
    for (key, value) in [
        (
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("bin").display()),
        ),
        ("HOME", root.display().to_string()),
        ("TERM", "xterm-256color".to_owned()),
        ("XDG_CONFIG_HOME", root.join("config").display().to_string()),
        ("XDG_STATE_HOME", root.join("state").display().to_string()),
        ("XDG_RUNTIME_DIR", root.display().to_string()),
        ("FAKE_ROOT", root.display().to_string()),
        ("FAKE_BINARY", binary.to_owned()),
        ("FAKE_SERVER", server.to_owned()),
        (
            "FAKE_CLIENT_STATUS",
            String::from_utf8(client_status.stdout).expect("utf-8 client status"),
        ),
    ] {
        command.env(key, value);
    }
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .expect("open pty");
    let mut child = pair
        .slave
        .spawn_command(command)
        .expect("run herdr --remote");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let (tx, rx) = mpsc::channel();
    let reading = thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(len) = reader.read(&mut buffer) {
            if len == 0 || tx.send(buffer[..len].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut output = String::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(bytes) => output.push_str(&String::from_utf8_lossy(&bytes)),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                child.kill().expect("kill timed-out herdr");
                panic!("herdr --remote timed out: {output}");
            }
        }
    }
    let status = child.wait().expect("wait for herdr --remote");
    drop(pair.master);
    reading.join().expect("join pty reader");
    let read = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
    let run = ReadinessRun {
        output,
        actions: read("actions"),
        start_command: read("start-command"),
        probes: read("probes"),
        success: status.success(),
    };
    drop(cleanup);
    run
}

#[test]
fn an_upstream_herdr_on_the_remote_is_rejected_and_left_alone() {
    // Upstream first on PATH with a compatible server: the case today's check would accept.
    let run = remote_readiness("upstream", "upstream");
    assert!(!run.success, "{}", run.output);
    assert!(
        run.output
            .contains("/home/remote/.local/bin/herdr on fake-host is herdr 0.9.5, not herdr-tui; it is left untouched"),
        "{}",
        run.output
    );
    assert!(
        run.output
            .contains("interactive terminal to approve installation"),
        "{}",
        run.output
    );
    assert!(run.actions.is_empty(), "{}", run.actions);

    // With this fork installed, an upstream server holding the session is still left running.
    let run = remote_readiness("fork", "upstream");
    assert!(!run.success, "{}", run.output);
    assert!(
        run.output.contains("is not herdr-tui (version 0.9.5"),
        "{}",
        run.output
    );
    assert!(run.output.contains("left running"), "{}", run.output);
    assert!(run.actions.is_empty(), "{}", run.actions);
}

#[test]
fn a_fork_remote_is_accepted_and_its_bridge_forces_core_sharing_and_session() {
    let run = remote_readiness("fork", "fork-core");
    assert_eq!(run.actions, "start\n", "{}", run.output);
    assert!(
        run.start_command.contains(
            "exec env HERDR_CORE_BACKEND=1 HERDR_CORE_REQUIRED=1 HERDR_SHARE_LAYOUT=1 HERDR_CORE_SESSION=default /home/remote/.local/bin/herdr remote-client-bridge"
        ),
        "{}",
        run.start_command
    );
}

#[test]
fn a_fork_server_still_deciding_on_sharing_is_probed_again_and_not_reported_as_a_mismatch() {
    let run = remote_readiness("fork", "fork-starting");
    assert_eq!(run.actions, "start\n", "{}", run.output);
    assert!(
        run.probes.starts_with("starting\ndecided\n"),
        "{}",
        run.probes
    );
    assert!(!run.output.contains("layout sharing"), "{}", run.output);
    assert!(!run.output.contains("server detach"), "{}", run.output);
}

#[test]
fn a_stale_fork_build_needs_an_interactive_update_and_changes_nothing_without_one() {
    let run = remote_readiness("stale", "fork-core");
    assert!(!run.success, "{}", run.output);
    assert!(
        run.output.contains("is build 0000stale000 and this one is"),
        "{}",
        run.output
    );
    assert!(
        run.output.contains("nothing was changed there"),
        "{}",
        run.output
    );
    assert!(run.actions.is_empty(), "{}", run.actions);
}
