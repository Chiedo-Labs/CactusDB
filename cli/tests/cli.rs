//! The `cactusdb` binary: user management, configuration checks, the shell, and a served process
//! that reloads on SIGHUP and stops cleanly on SIGTERM (the binary of the `cactusdb-cli` package).

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cactusdb_server::client::{BoltClient, ClientOptions};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_cactusdb"))
}

fn run_with_stdin(args: &[&str], stdin: &str) -> (bool, String, String) {
    let mut c = bin()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let o = c.wait_with_output().unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into(),
        String::from_utf8_lossy(&o.stderr).into(),
    )
}

#[test]
fn user_commands_manage_the_users_file() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().display().to_string();
    let (ok, out, err) = run_with_stdin(
        &[
            "user",
            "add",
            "root",
            "--role",
            "admin",
            "--password-stdin",
            "--data-dir",
            &dir,
        ],
        "root-password\n",
    );
    assert!(ok, "{err}");
    assert!(out.contains("added root (admin)"));
    let (ok, _, err) = run_with_stdin(
        &[
            "user",
            "add",
            "root",
            "--password-stdin",
            "--data-dir",
            &dir,
        ],
        "another-password\n",
    );
    assert!(!ok && err.contains("already exists"), "{err}");
    let (ok, _, err) = run_with_stdin(
        &[
            "user",
            "add",
            "weak",
            "--password-stdin",
            "--data-dir",
            &dir,
        ],
        "short\n",
    );
    assert!(!ok && err.contains("at least"), "{err}");
    let (ok, _, _) = run_with_stdin(
        &[
            "user",
            "add",
            "ann",
            "--role",
            "read-only",
            "--password-stdin",
            "--data-dir",
            &dir,
        ],
        "ann-password\n",
    );
    assert!(ok);
    let (_, out, _) = run_with_stdin(&["user", "list", "--data-dir", &dir], "");
    assert!(
        out.contains("root\tadmin") && out.contains("ann\tread-only"),
        "{out}"
    );
    assert!(
        run_with_stdin(
            &["user", "set-role", "ann", "read-write", "--data-dir", &dir],
            ""
        )
        .0
    );
    assert!(
        run_with_stdin(
            &[
                "user",
                "passwd",
                "ann",
                "--password-stdin",
                "--data-dir",
                &dir
            ],
            "new-ann-password\n"
        )
        .0
    );
    let (ok, _, err) = run_with_stdin(&["user", "remove", "root", "--data-dir", &dir], "");
    assert!(!ok && err.contains("last enabled administrator"), "{err}");
    assert!(run_with_stdin(&["user", "remove", "ann", "--data-dir", &dir], "").0);
    let text = std::fs::read_to_string(d.path().join("users.json")).unwrap();
    assert!(!text.contains("root-password") && text.contains("$argon2id$"));
}

#[test]
fn check_config_accepts_good_files_and_explains_bad_ones() {
    let d = tempfile::tempdir().unwrap();
    let good = d.path().join("good.toml");
    std::fs::write(
        &good,
        "[server]\ndata_dir = \"data\"\n[log]\nformat = \"json\"\n",
    )
    .unwrap();
    let (ok, out, err) = run_with_stdin(&["check-config", "--config", good.to_str().unwrap()], "");
    assert!(ok, "{err}");
    assert!(out.contains("format = \"json\"") && err.contains("valid"));
    let bad = d.path().join("bad.toml");
    std::fs::write(
        &bad,
        "[server]\ndata_dir = \"data\"\nbolt_listen = \"0.0.0.0:7687\"\n",
    )
    .unwrap();
    let (ok, _, err) = run_with_stdin(&["check-config", "--config", bad.to_str().unwrap()], "");
    assert!(!ok && err.contains("tls.mode"), "{err}");
    std::fs::write(&bad, "[server]\ntypo_key = 1\n").unwrap();
    let (ok, _, err) = run_with_stdin(&["check-config", "--config", bad.to_str().unwrap()], "");
    assert!(!ok && err.contains("typo_key"), "{err}");
}

#[test]
fn the_embedded_shell_runs_a_script_and_reports_failures() {
    let (ok, out, _) = run_with_stdin(
        &["shell"],
        "CREATE (:S {n: 1});\nMATCH (s:S) RETURN s.n AS n;\n",
    );
    assert!(ok);
    assert!(
        out.contains("1 nodes created") && out.contains("| 1 "),
        "{out}"
    );
    let (ok, out, err) = run_with_stdin(&["shell"], "RETRUN 1;\n");
    assert!(!ok, "a failing script exits non-zero");
    assert!(out.contains("error:") && err.contains("failed"));
}

fn wait_for(addr: &str, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while std::net::TcpStream::connect(addr).is_err() {
        assert!(Instant::now() < deadline, "{what} never came up");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn a_served_process_bootstraps_an_admin_reloads_on_sighup_and_stops_on_sigterm_with_data_kept() {
    let d = tempfile::tempdir().unwrap();
    let data = d.path().join("data").display().to_string();
    let (bolt, ops) = (free_port(), free_port());
    let (bolt_addr, ops_addr) = (format!("127.0.0.1:{bolt}"), format!("127.0.0.1:{ops}"));
    let spawn = || {
        bin()
            .args([
                "serve",
                "--data-dir",
                &data,
                "--set",
                &format!("server.bolt_listen=\"{bolt_addr}\""),
                "--set",
                &format!("ops.listen=\"{ops_addr}\""),
            ])
            .env("CACTUSDB_INITIAL_ADMIN_PASSWORD", "initial-password")
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let opts = |u: &str, p: &str| ClientOptions {
        user: u.into(),
        password: p.into(),
        ..Default::default()
    };

    let mut child = spawn();
    wait_for(&bolt_addr, "the server");
    let mut c = BoltClient::connect(&bolt_addr, &opts("admin", "initial-password"))
        .expect("bootstrap admin");
    c.run("CREATE (:Kept {v: 42})", vec![]).unwrap();

    // add a user with the CLI while the server runs; SIGHUP makes it visible at once
    assert!(
        run_with_stdin(
            &[
                "user",
                "add",
                "bob",
                "--role",
                "read-only",
                "--password-stdin",
                "--data-dir",
                &data
            ],
            "bob-password\n"
        )
        .0
    );
    let kill = |sig: &str, pid: u32| {
        assert!(
            Command::new("kill")
                .args([sig, &pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
    };
    kill("-HUP", child.id());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if BoltClient::connect(&bolt_addr, &opts("bob", "bob-password")).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "SIGHUP did not reload the users");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(c);

    kill("-TERM", child.id());
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "the server did not stop on SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(status.success(), "clean exit, got {status}");

    // restart on the same data: the data and the users are still there
    let mut child = spawn();
    wait_for(&bolt_addr, "the restarted server");
    let mut c = BoltClient::connect(&bolt_addr, &opts("bob", "bob-password")).unwrap();
    let r = c.run("MATCH (n:Kept) RETURN n.v AS v", vec![]).unwrap();
    assert_eq!(r.records[0][0], cactusdb_server::packstream::Pack::Int(42));
    drop(c);
    kill("-TERM", child.id());
    let _ = child.wait();
}

#[test]
fn serve_refuses_to_start_without_users_and_says_how_to_fix_it() {
    let d = tempfile::tempdir().unwrap();
    let data = d.path().join("data").display().to_string();
    let o = bin()
        .args([
            "serve",
            "--data-dir",
            &data,
            "--set",
            "server.bolt_listen=\"127.0.0.1:0\"",
            "--set",
            "ops.listen=\"\"",
        ])
        .env_remove("CACTUSDB_INITIAL_ADMIN_PASSWORD")
        .output()
        .unwrap();
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("cactusdb user add"), "{err}");
}

#[test]
fn the_embedded_shell_and_the_server_share_one_data_directory_layout() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().display().to_string();
    // the shell creates a graph and writes to it ...
    let (ok, _, err) = run_with_stdin(
        &["shell", "--data-dir", &dir, "--graph", "social"],
        "CREATE (:P {name: 'Ann'});\n:use other\nCREATE (:Q);\n",
    );
    assert!(ok, "{err}");
    // ... and the registry the server opens finds both graphs and the data, with no second layout
    // left behind at the top of the directory
    let g = cactusdb_graph::Graphs::open(
        d.path(),
        cactusdb_graph::Config::default(),
        cactusdb_graph::GraphsConfig::default(),
    )
    .unwrap();
    let names: Vec<String> = g.list().into_iter().map(|i| i.name).collect();
    assert_eq!(names, ["cactusdb", "other", "social"]);
    assert_eq!(g.get("social").unwrap().stats().nodes, 1);
    assert_eq!(g.get("other").unwrap().stats().nodes, 1);
    assert!(!d.path().join("wal").exists());
}

/// A served `cactusdb` process that is killed when the guard goes away, so a failed assertion does
/// not leave a server running.
struct Served(std::process::Child);

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The shell takes a `cactus://` connection string (user, password and graph in it), the old
/// `bolt://` and `neo4j://` spellings keep working, and a wrong scheme is explained.
#[test]
fn the_shell_connects_with_a_cactus_connection_string() {
    let d = tempfile::tempdir().unwrap();
    let data = d.path().join("data").display().to_string();
    let port = free_port();
    let addr = format!("127.0.0.1:{port}");
    let _server = Served(
        bin()
            .args([
                "serve",
                "--data-dir",
                &data,
                "--set",
                &format!("server.bolt_listen=\"{addr}\""),
                "--set",
                "ops.listen=\"\"",
                "--set",
                "graphs.auto_create=true",
            ])
            .env("CACTUSDB_INITIAL_ADMIN_PASSWORD", "initial-password")
            .env("RUST_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for(&addr, "the server");

    let shell = |args: &[&str], stdin: &str| {
        let mut all = vec!["shell"];
        all.extend_from_slice(args);
        run_with_stdin(&all, stdin)
    };
    // user, password and graph travel in the string; `cactus://` is plain Bolt, like `bolt://`
    let uri = format!("cactus://admin:initial-password@{addr}/from-uri");
    let (ok, _, err) = shell(&["--uri", &uri], "CREATE (:A);\n");
    assert!(ok, "{err}");
    // the graph in the string is where the data went: the same string reads it back
    let (ok, out, err) = shell(&["--uri", &uri], "MATCH (n:A) RETURN count(n) AS c;\n");
    assert!(ok && out.contains("| 1 "), "{out}{err}");
    // and the default graph does not have it (`-g` overrides the graph in the string)
    let (ok, out, err) = shell(
        &["--uri", &uri, "-g", "cactusdb"],
        "MATCH (n:A) RETURN count(n) AS c;\n",
    );
    assert!(ok && out.contains("| 0 "), "{out}{err}");
    // the old spellings still work, and a bare host:port still means bolt://
    for u in [
        format!("bolt://{addr}"),
        format!("neo4j://{addr}"),
        addr.clone(),
    ] {
        let (_, _, err) = shell(&["--uri", &u, "-g", "nope"], "RETURN 1;\n");
        assert!(
            !err.contains("unsupported scheme") && !err.contains("not a connection string"),
            "{u}: {err}"
        );
    }
    // a wrong scheme is explained, not guessed at
    let (ok, _, err) = shell(&["--uri", "http://localhost:7687"], "RETURN 1;\n");
    assert!(!ok && err.contains("unsupported scheme"), "{err}");
    // +s without anything to verify against says what to do
    let (ok, _, err) = shell(&["--uri", &format!("cactus+s://{addr}")], "RETURN 1;\n");
    assert!(!ok && err.contains("--tls-ca"), "{err}");
}
