//! Unknown config settings (#319) in the real binary: one warning at startup and on
//! reload that never prints a value, and `-check-config`, which reports them and errors
//! without writing, listening or starting anything. No network beyond loopback.
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// A private directory, removed when the test ends.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("cliproxy-check-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cliproxy"));
        cmd.current_dir(&self.0)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &self.0);
        cmd
    }

    fn check(&self, config: &str) -> Output {
        std::fs::write(self.0.join("config.yaml"), config).unwrap();
        self.command().arg("-check-config").output().unwrap()
    }

    /// Every entry with its bytes and modification time.
    fn entries(&self) -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)> {
        std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| {
                let modified = std::fs::metadata(&p).unwrap().modified().unwrap();
                (p.clone(), (std::fs::read(&p).unwrap_or_default(), modified))
            })
            .collect()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(output: &Output) -> String {
    [&output.stdout, &output.stderr]
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .concat()
}

#[test]
fn check_config_reports_unknown_settings_and_writes_nothing() {
    let dir = Dir::new("read-only");
    // The port is taken: a check that listened would fail.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    std::fs::write(
        dir.0.join("config.yaml"),
        format!(
            "config-version: 8\nserver: {{host: 127.0.0.1, port: {port}, server-id: hidden-value}}\n\
             management: {{secret-key: plain-management-key}}\noauth: {{auth-dir: ./auth}}\n\
             observability: {{logs: {{logging-to-file: true}}}}\nrouting: {{sesion-affinity: true}}\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.0.join(".env"), "PGSTORE_DSN=postgres://127.0.0.1:1/db\n").unwrap();
    let before = dir.entries();
    let output = dir
        .command()
        .args(["--log-file", "process.log", "-check-config", "-claude-login"])
        .output()
        .unwrap();
    let text = text(&output);
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("server.server-id") && text.contains("routing.sesion-affinity"),
        "{text}"
    );
    assert!(
        !text.contains("hidden-value") && !text.contains("plain-management-key"),
        "{text}"
    );
    // Nor does a malformed flag value reach the log file.
    let malformed = ["-check-config=typo", "--log-file", "process.log"];
    assert!(!dir.command().args(malformed).status().unwrap().success());
    assert_eq!(dir.entries(), before, "nothing is created or changed");
}

#[test]
fn check_config_fails_on_what_the_server_refuses() {
    let dir = Dir::new("errors");
    assert!(dir.check("port: 0\n").status.success());
    for (config, want) in [
        ("server: {port: many}\n", "server.port"),
        ("plugins: {}\n", "plugins"),
        ("gemini-api-key: [{api-key: hidden-value}]\n", "api-keys.gemini"),
        ("models: {catalog: relative.json}\n", "catalog"),
        ("storage: {backend: mongo}\n", "storage.backend"),
        ("tls: {enable: true}\n", "tls.cert"),
        ("auth-dir: ./config.yaml\n", "not a directory"),
        ("auth-dir: ./config.yaml/auth\n", "auth directory"),
        // Unknown settings are named next to the error.
        ("server: {port: many}\ntotally-unknown: 1\n", "totally-unknown"),
    ] {
        let output = dir.check(config);
        let text = text(&output);
        assert!(!output.status.success(), "{config}: {text}");
        assert!(
            text.contains(want) && !text.contains("hidden-value"),
            "{config}: {text}"
        );
    }
    std::fs::remove_file(dir.0.join("config.yaml")).unwrap();
    assert!(!dir.command().arg("-check-config").status().unwrap().success());
}

/// The child process, killed and reaped even when an assertion fails first.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The lines up to and including the first that holds `until`.
fn lines(rx: &Receiver<String>, until: &str) -> Vec<String> {
    let mut seen = Vec::new();
    loop {
        // Generous: only stops a broken test from hanging.
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(line) => seen.push(line),
            Err(_) => panic!("no {until:?} in:\n{}", seen.join("\n")),
        }
        if seen.last().unwrap().contains(until) {
            return seen;
        }
    }
}

fn write(path: &Path, extra: &str) {
    let config = format!(
        "config-version: 8\nserver: {{host: 127.0.0.1, port: 0}}\noauth: {{auth-dir: ./auth}}\nstorage: {{backend: none}}\n{extra}"
    );
    std::fs::write(path, config).unwrap();
}

#[test]
fn startup_and_reload_name_every_unknown_setting_in_one_warning() {
    let dir = Dir::new("warn");
    let path = dir.0.join("config.yaml");
    write(
        &path,
        "totally-unknown: hidden-value\nrouting: {sesion-affinity: true}\n",
    );
    let mut server = Server(
        dir.command()
            .arg("-local-model")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let (tx, rx) = channel();
    let out = server.0.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    let mut seen = lines(&rx, "listening");
    write(
        &path,
        "another-unknown: hidden-value\nrouting: {sesion-affinity: true}\n",
    );
    seen.extend(lines(&rx, "another-unknown"));
    let warnings: Vec<_> = seen.iter().filter(|l| l.contains("unknown settings")).collect();
    assert_eq!(warnings.len(), 2, "{seen:#?}");
    assert!(
        warnings[0].contains("routing.sesion-affinity, totally-unknown"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("another-unknown, routing.sesion-affinity"),
        "{warnings:?}"
    );
    assert!(!seen.iter().any(|l| l.contains("hidden-value")), "{seen:#?}");
}
