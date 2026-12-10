//! End-to-end tests of the `gono-cloud` binary.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const PASSWORD: &str = "correct horse battery staple";

fn gono_cloud() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gono-cloud"));
    command
        .env_remove("GONO_CLOUD_CONFIG")
        .env_remove("GONO_CLOUD_LOG");
    command
}

fn run(command: &mut Command) -> Output {
    command.output().expect("run gono-cloud")
}

fn run_with_stdin(command: &mut Command, input: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gono-cloud");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A temporary installation directory with a config file.
struct Instance {
    dir: tempfile::TempDir,
    addr: SocketAddr,
}

impl Instance {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let addr = free_port();
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                r#"
                [server]
                bind = "{addr}"
                base_url = "http://{addr}"

                [storage]
                data_dir = "data"

                [db]
                path = "db/gono-cloud.db"
                "#
            ),
        )
        .unwrap();
        Self { dir, addr }
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    fn db(&self) -> PathBuf {
        self.dir.path().join("db/gono-cloud.db")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = gono_cloud();
        command.arg("--config").arg(self.config()).args(args);
        command
    }

    fn init(&self) -> Output {
        run_with_stdin(
            &mut self.command(&["init", "--password-stdin"]),
            &format!("{PASSWORD}\n"),
        )
    }

    /// Adds a `[relay]` table that runs the relay on a free loopback port, and returns it.
    fn enable_relay(&self) -> SocketAddr {
        let relay = free_port();
        let mut config = std::fs::read_to_string(self.config()).unwrap();
        config.push_str(&format!(
            r#"
            [relay]
            enabled = true
            public_url = "https://relay.example.com"
            bind = "{relay}"
            "#
        ));
        std::fs::write(self.config(), config).unwrap();
        relay
    }
}

fn free_port() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn example_config() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../config.example.toml")
}

#[test]
fn help_lists_every_subcommand() {
    let output = run(gono_cloud().arg("--help"));
    assert!(output.status.success());
    let help = text(&output.stdout);
    for command in [
        "serve",
        "relay",
        "init",
        "config",
        "user",
        "app-password",
        "device",
        "licence",
        "mandates",
        "org",
        "s3",
        "rescan",
    ] {
        assert!(help.contains(command), "missing {command}:\n{help}");
    }
    assert!(help.contains("GONO_CLOUD_CONFIG"), "{help}");
}

#[test]
fn config_check_accepts_the_example() {
    let output = run(gono_cloud()
        .args(["config", "check", "--config"])
        .arg(example_config()));
    assert!(output.status.success(), "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert!(stdout.contains("Configuration OK"), "{stdout}");
    assert!(stdout.contains("127.0.0.1:16102"), "{stdout}");
    assert!(!stdout.contains("warning"), "{stdout}");
}

#[test]
fn config_check_reads_the_path_from_the_environment() {
    let output = run(gono_cloud()
        .args(["config", "check"])
        .env("GONO_CLOUD_CONFIG", example_config()));
    assert!(output.status.success(), "{}", text(&output.stderr));
}

#[test]
fn config_check_reports_every_invalid_value() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        r#"
        [server]
        bind = "0.0.0.0:16102"
        base_url = "https://cloud.example.com/sub"

        [storage]
        data_dir = "data"

        [db]
        path = "gono-cloud.db"

        [notify_push]
        ping_interval_secs = 0
        "#,
    )
    .unwrap();

    let output = run(gono_cloud()
        .args(["config", "check", "--config"])
        .arg(&config));
    assert!(!output.status.success());
    let stderr = text(&output.stderr);
    for key in [
        "server.bind",
        "server.base_url",
        "notify_push.ping_interval_secs",
    ] {
        assert!(stderr.contains(key), "missing {key}:\n{stderr}");
    }
}

#[test]
fn config_check_rejects_unknown_keys() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let example = std::fs::read_to_string(example_config()).unwrap();
    std::fs::write(&config, example.replace("[db]", "[db]\nmax_conections = 4")).unwrap();

    let output = run(gono_cloud()
        .args(["config", "check", "--config"])
        .arg(&config));
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("max_conections"));
}

/// Whether `line`, a commented line of `config.example.toml` without its `# `, is a sample's
/// TOML (a table header or a `key = value` line) rather than prose.
fn is_sample_line(line: &str) -> bool {
    let key = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-.\"".contains(c))
    };
    match line.strip_prefix('[') {
        Some(header) => header.strip_suffix(']').is_some_and(key),
        None => line.split_once(" = ").is_some_and(|(name, _)| key(name)),
    }
}

/// `text` with the commented samples that start at a `# [<prefix>` line of `prefixes`
/// uncommented, as an operator uncomments them: each runs to the next line that is not a
/// comment, and only its TOML lines lose their `# `, the prose stays a comment. A placeholder
/// hash (`plugin_sha256 = "..."`) becomes one that fits.
fn uncomment_samples(text: &str, prefixes: &[&str]) -> String {
    let mut uncommented = String::new();
    let mut in_sample = false;
    for line in text.lines() {
        let sample = line.strip_prefix("# ");
        if !line.starts_with('#') {
            in_sample = false;
        } else if sample.is_some_and(|sample| prefixes.iter().any(|p| sample.starts_with(p))) {
            in_sample = true;
        }
        match sample {
            Some(sample) if in_sample && sample.starts_with("plugin_sha256 = ") => {
                uncommented.push_str(&format!("plugin_sha256 = \"{}\"\n", "0".repeat(64)));
            }
            Some(sample) if in_sample && is_sample_line(sample) => {
                uncommented.push_str(sample);
                uncommented.push('\n');
            }
            _ => {
                uncommented.push_str(line);
                uncommented.push('\n');
            }
        }
    }
    uncommented
}

/// The commented samples of `config.example.toml` (the licence key, the product with its
/// tiers, plans, sale, coupons and meters, billing and the payment channels) pass the checks of
/// `config check` once uncommented, without warnings. Loading the plugins, which the samples
/// only name, is left out.
#[test]
fn config_example_samples_are_valid_uncommented() {
    let example = std::fs::read_to_string(example_config()).unwrap();
    let uncommented = uncomment_samples(
        &example,
        &["[licence]", "[products.", "[billing]", "[payments."],
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, &uncommented).unwrap();

    let config = gono_server_core::Config::load(&path).unwrap_or_else(|err| {
        let cause = std::error::Error::source(&err).map(ToString::to_string);
        panic!("{err} {}", cause.unwrap_or_default())
    });
    assert!(config.warnings().is_empty(), "{:?}", config.warnings());

    // Every sample was uncommented.
    assert!(config.licence.is_some());
    assert!(config.payments.contains_key("wechat-pay"));
    assert!(config.payments.contains_key("example-store"));
    let product = config
        .products
        .find("example-app")
        .expect("the sample product");
    assert!(product.sale.is_some() && !product.coupons.is_empty());
    assert!(!product.meters.is_empty() && !product.services.is_empty());
    assert!(product.plans.iter().any(|plan| plan.credits));
    assert!(
        product
            .plans
            .iter()
            .any(|plan| plan.trial_mandate && plan.converts_to.is_some())
    );
}

/// `config check` shows the mail server and names its password file, never the password, and
/// `serve` does not start without that file.
#[test]
fn config_check_shows_the_mail_server_but_not_its_password() {
    let instance = Instance::new();
    let mut config = std::fs::read_to_string(instance.config()).unwrap();
    config.push_str(
        r#"
        [smtp]
        enabled = true
        host = "smtp.example.com"
        port = 587
        security = "starttls"
        username = "cloud@example.com"
        password_file = "smtp-password"
        from = "Gono Cloud <cloud@example.com>"
        "#,
    );
    std::fs::write(instance.config(), config).unwrap();
    let password_file = instance.dir.path().join("smtp-password");

    let check = run(&mut instance.command(&["config", "check"]));
    assert!(check.status.success(), "{}", text(&check.stderr));
    let shown = text(&check.stdout);
    for expected in [
        "smtp.enabled                    true",
        "smtp.host                       smtp.example.com",
        "smtp.port                       587",
        "smtp.security                   starttls",
        "smtp.username                   cloud@example.com",
        "smtp.from                       Gono Cloud <cloud@example.com>",
    ] {
        assert!(shown.contains(expected), "{expected} in {shown}");
    }
    assert!(
        shown.contains(&format!("{} (missing)", password_file.display())),
        "{shown}"
    );
    assert!(!shown.contains("warning"), "{shown}");

    assert!(instance.init().status.success());
    let serve = run(&mut instance.command(&["serve"]));
    assert!(!serve.status.success());
    assert!(
        text(&serve.stderr).contains("smtp.password_file"),
        "{}",
        text(&serve.stderr)
    );

    std::fs::write(&password_file, "very secret\n").unwrap();
    let shown = text(&run(&mut instance.command(&["config", "check"])).stdout);
    assert!(!shown.contains("(missing)"), "{shown}");
    assert!(
        !shown.contains("very secret"),
        "the password is never shown: {shown}"
    );

    // Plain SMTP is for a mail server on this host only.
    let config = std::fs::read_to_string(instance.config())
        .unwrap()
        .replace("security = \"starttls\"", "security = \"none\"");
    std::fs::write(instance.config(), config).unwrap();
    let refused = run(&mut instance.command(&["config", "check"]));
    assert!(!refused.status.success());
    assert!(
        text(&refused.stderr).contains("smtp.security"),
        "{}",
        text(&refused.stderr)
    );
}

/// `config check` shows the mini program and names the file of its AppSecret, never the
/// secret, and `serve` does not start without that file or with an empty one.
#[test]
fn config_check_shows_the_mini_program_but_not_its_secret() {
    let instance = Instance::new();
    let mut config = std::fs::read_to_string(instance.config()).unwrap();
    config.push_str(
        r#"
        [wechat]
        enabled = true
        app_id = "wxd930ea5d5a258f4f"
        secret_file = "wechat-secret"
        qr_url_prefix = "https://cloud.example.com/q/"
        "#,
    );
    std::fs::write(instance.config(), config).unwrap();
    let secret_file = instance.dir.path().join("wechat-secret");

    let check = run(&mut instance.command(&["config", "check"]));
    assert!(check.status.success(), "{}", text(&check.stderr));
    let shown = text(&check.stdout);
    for expected in [
        "wechat.enabled                  true",
        "wechat.app_id                   wxd930ea5d5a258f4f",
        "wechat.qr_url_prefix            https://cloud.example.com/q/",
        "wechat.verify_file              (none)",
    ] {
        assert!(shown.contains(expected), "{expected} in {shown}");
    }
    assert!(
        shown.contains(&format!("{} (missing)", secret_file.display())),
        "{shown}"
    );

    assert!(instance.init().status.success());
    let serve = run(&mut instance.command(&["serve"]));
    assert!(!serve.status.success());
    assert!(
        text(&serve.stderr).contains("wechat.secret_file"),
        "{}",
        text(&serve.stderr)
    );
    std::fs::write(&secret_file, "\n").unwrap();
    let serve = run(&mut instance.command(&["serve"]));
    assert!(!serve.status.success());
    assert!(
        text(&serve.stderr).contains("is empty"),
        "{}",
        text(&serve.stderr)
    );

    std::fs::write(&secret_file, "0123456789abcdef0123456789abcdef\n").unwrap();
    let shown = text(&run(&mut instance.command(&["config", "check"])).stdout);
    assert!(!shown.contains("(missing)"), "{shown}");
    assert!(
        !shown.contains("0123456789abcdef"),
        "the secret is never shown: {shown}"
    );

    // A link prefix the console would not take is refused.
    let config = std::fs::read_to_string(instance.config())
        .unwrap()
        .replace("https://cloud.example.com/q/", "http://cloud.example.com/q");
    std::fs::write(instance.config(), config).unwrap();
    let refused = run(&mut instance.command(&["config", "check"]));
    assert!(!refused.status.success());
    assert!(
        text(&refused.stderr).contains("wechat.qr_url_prefix"),
        "{}",
        text(&refused.stderr)
    );
}

#[test]
fn config_check_shows_the_redirect_uris_but_not_the_client_secrets() {
    let instance = Instance::new();
    let mut config = std::fs::read_to_string(instance.config()).unwrap();
    config.push_str(
        r#"
        [oauth.github]
        enabled = true
        client_id = "Ov23liAbCdEf"
        client_secret_file = "github-secret"
        "#,
    );
    std::fs::write(instance.config(), config).unwrap();
    let secret_file = instance.dir.path().join("github-secret");
    let check = run(&mut instance.command(&["config", "check"]));
    assert!(check.status.success(), "{}", text(&check.stderr));
    let shown = text(&check.stdout);
    for expected in [
        "oauth.google.enabled            false",
        "oauth.github.enabled            true",
        "oauth.github.client_id          Ov23liAbCdEf",
        "oauth.github.allow_signup       false",
        &format!(
            "oauth.github redirect URI       http://{}/login/oauth/github/callback",
            instance.addr
        ),
    ] {
        assert!(shown.contains(expected), "{expected} in {shown}");
    }
    assert!(
        shown.contains(&format!("{} (missing)", secret_file.display())),
        "{shown}"
    );
    // `serve` reads the secret when it starts and refuses to start without it.
    assert!(instance.init().status.success());
    let serve = run(&mut instance.command(&["serve"]));
    assert!(!serve.status.success());
    assert!(
        text(&serve.stderr).contains("oauth.github.client_secret_file"),
        "{}",
        text(&serve.stderr)
    );
    std::fs::write(&secret_file, "s3cr3t-of-the-app\n").unwrap();
    let shown = text(&run(&mut instance.command(&["config", "check"])).stdout);
    assert!(!shown.contains("s3cr3t-of-the-app"), "{shown}");
}

#[test]
fn missing_config_files_get_a_hint() {
    let output = run(gono_cloud().args(["config", "check", "--config", "/nonexistent.toml"]));
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("--config"));
}

#[test]
fn init_creates_the_first_admin_exactly_once() {
    let instance = Instance::new();

    let output = instance.init();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert!(stdout.contains("admin"), "{stdout}");
    assert!(instance.db().exists());
    assert!(instance.dir.path().join("data").is_dir());
    for stream in [&output.stdout, &output.stderr] {
        assert!(!text(stream).contains(PASSWORD), "password leaked");
    }

    let again = instance.init();
    assert!(!again.status.success());
    assert!(
        text(&again.stderr).contains("already contains users"),
        "{}",
        text(&again.stderr)
    );
}

#[test]
fn init_needs_a_terminal_or_password_stdin() {
    let instance = Instance::new();
    let output = run(instance.command(&["init"]).stdin(Stdio::null()));
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("--password-stdin"));
}

#[test]
fn init_rejects_weak_passwords_without_echoing_them() {
    let instance = Instance::new();
    let output = run_with_stdin(
        &mut instance.command(&["init", "--password-stdin"]),
        "short\n",
    );
    assert!(!output.status.success());
    let stderr = text(&output.stderr);
    assert!(stderr.contains("at least 8 characters"), "{stderr}");
    assert!(!stderr.contains("short\n") && !stderr.contains("\"short\""));
}

#[test]
fn serve_requires_an_initialized_database() {
    let instance = Instance::new();
    let output = run(&mut instance.command(&["serve"]));
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("gono-cloud init"));
    assert!(
        !instance.db().exists(),
        "serve must not create the database"
    );
}

/// Rows of the admin's `files` table, as `(rel_path, size)`, ordered by path.
async fn file_rows(instance: &Instance) -> Vec<(String, i64)> {
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", instance.db().display()))
        .await
        .unwrap();
    let rows =
        sqlx::query_as("SELECT rel_path, size FROM files WHERE owner_id = 1 ORDER BY rel_path")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    rows
}

#[tokio::test]
async fn rescan_reconciles_changes_made_behind_the_servers_back() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let files = instance.dir.path().join("data/files/1");
    std::fs::create_dir_all(files.join("docs")).unwrap();
    std::fs::write(files.join("docs/a.txt"), "hello").unwrap();
    std::fs::write(files.join("Cafe\u{301}.txt"), "nfd").unwrap();

    let dry = run(&mut instance.command(&["rescan", "admin", "--dry-run"]));
    assert!(dry.status.success(), "{}", text(&dry.stderr));
    let report = text(&dry.stdout);
    assert!(report.contains("Dry run"), "{report}");
    assert!(
        report.contains("would rename to NFC: /Caf\u{e9}.txt"),
        "{report}"
    );
    assert!(report.contains("would add:    /docs"), "{report}");
    assert!(
        file_rows(&instance).await.is_empty(),
        "a dry run changes nothing"
    );
    assert!(
        std::fs::read_dir(&files)
            .unwrap()
            .any(|entry| entry.unwrap().file_name() == "Cafe\u{301}.txt")
    );

    let done = run(&mut instance.command(&["rescan", "admin"]));
    assert!(done.status.success(), "{}", text(&done.stderr));
    let report = text(&done.stdout);
    assert!(
        report.contains("renamed to NFC:   /Caf\u{e9}.txt"),
        "{report}"
    );
    assert_eq!(
        file_rows(&instance).await,
        [
            (String::new(), 8),
            ("Caf\u{e9}.txt".to_owned(), 3),
            ("docs".to_owned(), 5),
            ("docs/a.txt".to_owned(), 5),
        ]
    );
    let again = run(&mut instance.command(&["rescan", "--all"]));
    assert!(text(&again.stdout).contains("Everything was up to date."));

    std::fs::remove_file(files.join("docs/a.txt")).unwrap();
    let scoped = run(&mut instance.command(&["rescan", "admin", "--path", "/docs"]));
    assert!(scoped.status.success(), "{}", text(&scoped.stderr));
    assert!(text(&scoped.stdout).contains("removed:  /docs/a.txt"));
    assert_eq!(file_rows(&instance).await[0], (String::new(), 3));

    let missing = run(&mut instance.command(&["rescan", "admin", "--path", "/nope"]));
    assert_eq!(missing.status.code(), Some(1));
    assert!(text(&missing.stderr).contains("does not exist"));
}

/// `rescan --checksums` computes the MD5s that files changed behind the server's back lack;
/// a dry run only counts them.
#[tokio::test]
async fn rescan_fills_in_missing_checksums() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let files = instance.dir.path().join("data/files/1");
    std::fs::create_dir_all(files.join("docs")).unwrap();
    std::fs::write(files.join("docs/a.txt"), "hello").unwrap();
    std::fs::write(files.join("b.txt"), "hello world").unwrap();
    let md5s = || async {
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", instance.db().display()))
            .await
            .unwrap();
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT rel_path, lower(hex(md5)) FROM files WHERE owner_id = 1 AND is_dir = 0 \
             ORDER BY rel_path",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows
    };

    let dry = run(&mut instance.command(&["rescan", "admin", "--checksums", "--dry-run"]));
    assert!(dry.status.success(), "{}", text(&dry.stderr));
    assert!(
        text(&dry.stdout).contains("files without an MD5: 0"),
        "nothing is recorded in a dry run yet: {}",
        text(&dry.stdout)
    );
    let done = run(&mut instance.command(&["rescan", "admin", "--checksums"]));
    assert!(done.status.success(), "{}", text(&done.stderr));
    let report = text(&done.stdout);
    assert!(report.contains("MD5s computed: 2, skipped"), "{report}");
    assert_eq!(
        md5s().await,
        [
            (
                "b.txt".to_owned(),
                Some("5eb63bbbe01eeed093cb22bb8f5acdc3".to_owned())
            ),
            (
                "docs/a.txt".to_owned(),
                Some("5d41402abc4b2a76b9719d911017c592".to_owned())
            ),
        ]
    );
    let again = run(&mut instance.command(&["rescan", "--all", "--checksums", "--dry-run"]));
    assert!(text(&again.stdout).contains("files without an MD5: 0"));
}

/// The next text frame within ten seconds (pings are answered while reading).
#[cfg(unix)]
async fn next_text(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Option<String> {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;
    loop {
        match tokio::time::timeout(Duration::from_secs(10), socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => return Some(text.to_string()),
            Ok(Some(Ok(_))) => {}
            _ => return None,
        }
    }
}

/// A rescan run next to the server reaches notify_push clients through the change log.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn rescan_changes_are_pushed_by_a_running_server() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let instance = Instance::new();
    assert!(instance.init().status.success());
    let services = run(&mut instance.command(&["user", "services", "admin", "--enable", "webdav"]));
    assert!(services.status.success(), "{}", text(&services.stderr));
    let add = run(&mut instance.command(&["app-password", "add", "admin", "--label", "push"]));
    let password = app_password_from(&add);
    let mut child = instance
        .command(&["serve"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let addr = instance.addr;
    wait_for_get(&mut child, addr, "/healthz");

    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/push/ws"))
        .await
        .unwrap();
    socket.send(Message::text("admin")).await.unwrap();
    socket.send(Message::text(password)).await.unwrap();
    assert_eq!(
        next_text(&mut socket).await.as_deref(),
        Some("authenticated")
    );

    std::fs::write(instance.dir.path().join("data/files/1/dropped.txt"), "x").unwrap();
    let rescan = run(&mut instance.command(&["rescan", "admin"]));
    assert!(rescan.status.success(), "{}", text(&rescan.stderr));
    assert_eq!(next_text(&mut socket).await.as_deref(), Some("notify_file"));

    child.kill().unwrap();
    child.wait().unwrap();
}

/// Extracts the value of the `App password: <value>` line.
fn app_password_from(output: &Output) -> String {
    let stdout = text(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("App password: "))
        .unwrap_or_else(|| panic!("no app password in output:\n{stdout}"))
        .to_owned()
}

#[test]
fn users_can_be_managed() {
    let instance = Instance::new();
    assert!(instance.init().status.success());

    let add = run_with_stdin(
        &mut instance.command(&[
            "user",
            "add",
            "alice",
            "--display-name",
            "Alice Example",
            "--password-stdin",
        ]),
        &format!("{PASSWORD}\n"),
    );
    assert!(add.status.success(), "{}", text(&add.stderr));
    assert!(instance.dir.path().join("data/files/2").is_dir());
    assert!(instance.dir.path().join("data/uploads/2").is_dir());

    let duplicate = run_with_stdin(
        &mut instance.command(&["user", "add", "alice", "--password-stdin"]),
        &format!("{PASSWORD}\n"),
    );
    assert!(!duplicate.status.success());
    assert!(text(&duplicate.stderr).contains("already exists"));

    for args in [
        &["user", "disable", "alice"][..],
        &["user", "enable", "alice"],
    ] {
        let output = run(&mut instance.command(args));
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
    }
    let set_password = run_with_stdin(
        &mut instance.command(&["user", "set-password", "alice", "--password-stdin"]),
        "another good password\n",
    );
    assert!(
        set_password.status.success(),
        "{}",
        text(&set_password.stderr)
    );

    let list = run(&mut instance.command(&["user", "list"]));
    assert!(list.status.success());
    let listing = text(&list.stdout);
    assert!(listing.contains("Alice Example"), "{listing}");
    assert!(
        listing
            .lines()
            .any(|line| line.starts_with("1 ") && line.contains("admin"))
    );

    std::fs::write(instance.dir.path().join("data/files/2/kept.txt"), "kept").unwrap();
    let delete = run(&mut instance.command(&["user", "delete", "alice"]));
    assert!(delete.status.success(), "{}", text(&delete.stderr));
    assert!(!instance.dir.path().join("data/files/2").exists());
    let deleted: Vec<_> = std::fs::read_dir(instance.dir.path().join("data/deleted"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(deleted.len(), 1);
    assert!(deleted[0].join("files/kept.txt").is_file());

    let missing = run(&mut instance.command(&["user", "delete", "alice"]));
    assert!(!missing.status.success());
    assert!(text(&missing.stderr).contains("does not exist"));

    // The only admin can be neither disabled nor deleted.
    for args in [
        &["user", "disable", "admin"][..],
        &["user", "delete", "admin"],
    ] {
        let output = run(&mut instance.command(args));
        assert!(!output.status.success(), "{args:?}");
        assert!(
            text(&output.stderr).contains("last enabled admin"),
            "{args:?}: {}",
            text(&output.stderr)
        );
    }
}

/// The line of `user list` that shows one account.
fn listed(instance: &Instance, username: &str) -> String {
    let list = run(&mut instance.command(&["user", "list"]));
    assert!(list.status.success(), "{}", text(&list.stderr));
    text(&list.stdout)
        .lines()
        .find(|line| line.split_whitespace().nth(1) == Some(username))
        .unwrap_or_else(|| panic!("{username} is not listed"))
        .to_owned()
}

#[test]
fn admins_can_be_promoted_and_demoted_and_renamed() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let add = run_with_stdin(
        &mut instance.command(&["user", "add", "alice", "--password-stdin"]),
        &format!("{PASSWORD}\n"),
    );
    assert!(add.status.success(), "{}", text(&add.stderr));

    // The only admin cannot be demoted.
    let demote = run(&mut instance.command(&["user", "demote", "admin"]));
    assert!(!demote.status.success());
    assert!(
        text(&demote.stderr).contains("last enabled admin"),
        "{}",
        text(&demote.stderr)
    );

    // Columns: ID, USERNAME, DISPLAY NAME (one word here), ADMIN, ENABLED, SERVICES, CREATED.
    let admin_column = |username: &str| {
        let line = listed(&instance, username);
        line.split_whitespace().nth(3).unwrap().to_owned()
    };
    let promote = run(&mut instance.command(&["user", "promote", "alice"]));
    assert!(promote.status.success(), "{}", text(&promote.stderr));
    assert_eq!(admin_column("alice"), "yes");
    let demote = run(&mut instance.command(&["user", "demote", "admin"]));
    assert!(demote.status.success(), "{}", text(&demote.stderr));
    assert_eq!(admin_column("admin"), "no");

    let rename =
        run(&mut instance.command(&["user", "set-display-name", "alice", "Alice Example"]));
    assert!(rename.status.success(), "{}", text(&rename.stderr));
    assert!(listed(&instance, "alice").contains("Alice Example"));
    let invalid = run(&mut instance.command(&["user", "set-display-name", "alice", "  "]));
    assert!(!invalid.status.success());
    assert!(text(&invalid.stderr).contains("invalid display name"));
    let missing = run(&mut instance.command(&["user", "promote", "nobody"]));
    assert!(!missing.status.success());
    assert!(text(&missing.stderr).contains("does not exist"));
}

#[test]
fn services_start_off_and_can_be_switched() {
    let instance = Instance::new();
    let init = instance.init();
    assert!(init.status.success());
    assert!(text(&init.stdout).contains("user services admin --enable all"));
    // Columns: ID, USERNAME, DISPLAY NAME (one word here), ADMIN, ENABLED, SERVICES, CREATED.
    let services_column = || {
        let line = listed(&instance, "admin");
        line.split_whitespace().nth(5).unwrap().to_owned()
    };
    assert_eq!(services_column(), "none");

    let shown = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(output.status.success(), "{}", text(&output.stderr));
        text(&output.stdout)
    };
    // The relay brings direct connections along.
    let table = shown(&["user", "services", "admin", "--enable", "webdav,relay"]);
    assert!(table.contains("relay") && table.contains("on"), "{table}");
    assert_eq!(services_column(), "webdav,direct,relay");
    // Without direct connections there is no relay either.
    shown(&["user", "services", "admin", "--disable", "direct"]);
    assert_eq!(services_column(), "webdav");
    shown(&[
        "user",
        "services",
        "admin",
        "--enable",
        "all",
        "--disable",
        "s3",
    ]);
    assert_eq!(services_column(), "files,webdav,direct,relay");
    // The switch, and what grants the service beside it: nothing here.
    let table = shown(&["user", "services", "admin"]);
    assert!(table.starts_with("SERVICE  admin  GRANTED BY"), "{table}");
    assert!(
        table
            .lines()
            .any(|line| { line.split_whitespace().collect::<Vec<_>>() == ["s3", "off", "-"] }),
        "{table}"
    );

    let unknown = run(&mut instance.command(&["user", "services", "admin", "--enable", "ftp"]));
    assert!(!unknown.status.success());
    assert!(
        text(&unknown.stderr).contains("unknown service"),
        "{}",
        text(&unknown.stderr)
    );
}

#[tokio::test]
async fn identities_are_listed_and_unlinked_but_the_last_way_in_stays() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let shown = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(output.status.success(), "{}", text(&output.stderr));
        text(&output.stdout)
    };
    assert!(
        shown(&["user", "identities", "admin"]).contains("admin has no third-party identities"),
    );
    // A WeChat identity, as the mini program binds one, and an account without a password.
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", instance.db().display()))
        .await
        .unwrap();
    for sql in [
        "UPDATE id_sequences SET last_id = last_id + 1 WHERE name = 'external_identities'",
        "INSERT INTO external_identities (id, user_id, provider, realm, subject, label, \
         created_at, last_seen_at) VALUES (1, 1, 'wechat', 'wxd930ea5d5a258f4f', 'oAdmin', '', \
         1800000000, 1800000000)",
        "UPDATE users SET password_hash = NULL WHERE id = 1",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let listed = shown(&["user", "identities", "admin"]);
    assert!(
        listed.contains("PROVIDER")
            && listed.contains("wechat")
            && listed.contains("wxd930ea5d5a258f4f"),
        "{listed}"
    );
    assert!(
        !listed.contains("oAdmin"),
        "subjects are never shown: {listed}"
    );
    assert!(
        listed.contains("admin has no web login password"),
        "{listed}"
    );

    // The last way in stays until the account has a password.
    let refused = run(&mut instance.command(&["user", "unlink", "admin", "wechat"]));
    assert!(!refused.status.success());
    assert!(
        text(&refused.stderr).contains("user set-password admin"),
        "{}",
        text(&refused.stderr)
    );
    let unknown = run(&mut instance.command(&["user", "unlink", "admin", "facebook"]));
    assert!(!unknown.status.success());
    let set = run_with_stdin(
        &mut instance.command(&["user", "set-password", "admin", "--password-stdin"]),
        &format!("{PASSWORD}\n"),
    );
    assert!(set.status.success(), "{}", text(&set.stderr));
    let unlinked = shown(&["user", "unlink", "admin", "wechat"]);
    assert!(
        unlinked.contains("Unbound the wechat identity of admin"),
        "{unlinked}"
    );
    assert!(shown(&["user", "identities", "admin"]).contains("no third-party identities"));
    assert!(shown(&["user", "unlink", "admin", "wechat"]).contains("admin has no wechat identity"));

    // The audit log names the command line.
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", instance.db().display()))
        .await
        .unwrap();
    let kinds: Vec<(String, String)> =
        sqlx::query_as("SELECT kind, actor FROM audit_log WHERE user_id = 1 ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    assert_eq!(
        kinds,
        [
            ("password.set".to_owned(), "cli".to_owned()),
            ("identity.unbound".to_owned(), "cli".to_owned())
        ]
    );
}

#[test]
fn app_passwords_are_shown_once_and_can_be_revoked() {
    let instance = Instance::new();
    assert!(instance.init().status.success());

    let add = run(&mut instance.command(&[
        "app-password",
        "add",
        "admin",
        "--label",
        "phone",
        "--scope",
        "/Photos=/Media/Photos:view",
        "--scope",
        "/Inbox=/Inbox:full",
    ]));
    assert!(add.status.success(), "{}", text(&add.stderr));
    let password = app_password_from(&add);
    assert_eq!(password.len(), 29, "{password}");
    assert!(!text(&add.stderr).contains(&password));

    let list = run(&mut instance.command(&["app-password", "list", "admin"]));
    assert!(list.status.success());
    let listing = text(&list.stdout);
    assert!(listing.contains("phone"), "{listing}");
    assert!(listing.contains("/Photos=/Media/Photos:view"), "{listing}");
    assert!(listing.contains("/Inbox=/Inbox:full"), "{listing}");
    assert!(
        !listing.contains(&password),
        "list must never show the value"
    );

    let nested = run(&mut instance.command(&[
        "app-password",
        "add",
        "admin",
        "--label",
        "nested",
        "--scope",
        "/=/:view",
        "--scope",
        "/a=/a:full",
    ]));
    assert!(!nested.status.success());
    assert!(
        text(&nested.stderr).contains("nested"),
        "{}",
        text(&nested.stderr)
    );

    let full = run(&mut instance.command(&["app-password", "add", "admin", "--label", "laptop"]));
    assert!(full.status.success());
    assert!(
        text(&full.stdout).contains("/=/:full"),
        "{}",
        text(&full.stdout)
    );

    let delete = run(&mut instance.command(&["app-password", "delete", "admin", "1"]));
    assert!(delete.status.success(), "{}", text(&delete.stderr));
    let again = run(&mut instance.command(&["app-password", "delete", "admin", "1"]));
    assert!(!again.status.success());

    let db = std::fs::read(instance.db()).unwrap();
    assert!(
        !db.windows(password.len())
            .any(|window| window == password.as_bytes()),
        "the plaintext app password must not be stored"
    );
}

#[tokio::test]
async fn the_two_step_key_is_created_once_and_its_loss_stops_serve() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let key = instance.dir.path().join("two-factor.key");
    let bytes = std::fs::read(&key).expect("init creates the key");
    assert_eq!(bytes.len(), 32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640, "{mode:o}");
    }
    let check = text(&run(&mut instance.command(&["config", "check"])).stdout);
    assert!(
        check.contains("two_factor.key_file") && !check.contains("(missing)"),
        "{check}"
    );

    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", instance.db().display()))
        .await
        .unwrap();
    sqlx::query("INSERT INTO two_factor (user_id, secret, enabled_at) VALUES (1, x'00', 0)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    // The secrets cannot be read without the key: serve does not start.
    std::fs::remove_file(&key).unwrap();
    let serve = run(&mut instance.command(&["serve"]));
    assert!(!serve.status.success());
    let logs = format!("{}{}", text(&serve.stdout), text(&serve.stderr));
    assert!(logs.contains("two_factor.key_file"), "{logs}");
    assert!(logs.contains("reset-two-factor"), "{logs}");

    let reset = run(&mut instance.command(&["user", "reset-two-factor", "admin"]));
    assert!(reset.status.success(), "{}", text(&reset.stderr));
    assert!(text(&reset.stdout).contains("Reset the two-step verification of admin"));
    let again = run(&mut instance.command(&["user", "reset-two-factor", "admin"]));
    assert!(text(&again.stdout).contains("has no two-step verification"));
}

#[test]
fn the_licence_key_is_made_once_and_entitlements_are_granted() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let shown = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(output.status.success(), "{}", text(&output.stderr));
        text(&output.stdout)
    };
    let refused = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(!output.status.success(), "{}", text(&output.stdout));
        text(&output.stderr)
    };

    // Without [licence] there is no key to make.
    assert!(refused(&["licence", "keygen"]).contains("[licence]"));
    assert!(shown(&["config", "check"]).contains("no licences issued"));
    assert!(shown(&["config", "check"]).contains("no product pages"));
    let mut config = std::fs::read_to_string(instance.config()).unwrap();
    config.push_str(
        "\n[licence]\nkey_id = \"test-1\"\n\n\
         [products.example-app]\nname = \"Example App\"\nclass = \"licence-only\"\n\n\
         [products.example-app.plans.year]\nmonths = 12\n\n\
         [products.example-app.plans.week]\ndays = 7\n\n\
         [products.example-remote]\nname = \"Example Remote\"\n",
    );
    std::fs::write(instance.config(), config).unwrap();
    assert!(refused(&["licence", "public-key"]).contains("licence keygen"));

    let made = shown(&["licence", "keygen"]);
    assert!(made.contains("key_id:     test-1"), "{made}");
    let public_key = made
        .lines()
        .find_map(|line| line.strip_prefix("public_key: "))
        .unwrap()
        .to_owned();
    assert_eq!(public_key.len(), 64);
    assert!(public_key.bytes().all(|b| b.is_ascii_hexdigit()));
    let key = instance.dir.path().join("licence.key");
    assert_eq!(std::fs::read(&key).unwrap().len(), 32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640, "{mode:o}");
    }
    // Never replaced; printed again on request.
    assert!(refused(&["licence", "keygen"]).contains("never replaced"));
    assert!(shown(&["licence", "public-key"]).contains(&public_key));
    let check = shown(&["config", "check"]);
    assert!(
        check.contains("test-1") && !check.contains("(missing)"),
        "{check}"
    );
    assert!(
        check.contains("licence-only; tiers default; plans week (7 days), year (12 months)"),
        "{check}"
    );

    // Entitlements.
    let none = shown(&["user", "entitlement", "admin", "--product", "example-app"]);
    assert!(
        none.contains("admin has no entitlement to example-app"),
        "{none}"
    );
    let granted = shown(&[
        "user",
        "entitlement",
        "admin",
        "--product",
        "example-app",
        "--grant",
        "year",
    ]);
    assert!(
        granted.contains("Granted admin the plan year (default) of example-app"),
        "{granted}"
    );
    assert!(granted.contains("(active)"), "{granted}");
    assert!(granted.contains("0 of 5 taken"), "{granted}");
    assert!(granted.contains("No device of example-app"), "{granted}");
    assert!(granted.contains("Tier:       default"), "{granted}");
    assert!(
        granted
            .lines()
            .any(|line| line.contains("year") && line.contains("admin") && line.ends_with("cli")),
        "{granted}"
    );
    let seats = shown(&[
        "user",
        "entitlement",
        "admin",
        "--product",
        "example-app",
        "--seats",
        "3",
    ]);
    assert!(seats.contains("0 of 3 taken"), "{seats}");
    assert!(
        refused(&["user", "entitlement", "admin", "--product", "other"])
            .contains("does not know the product")
    );
    assert!(
        refused(&[
            "user",
            "entitlement",
            "admin",
            "--product",
            "example-app",
            "--grant",
            "month"
        ])
        .contains("its plans are week, year")
    );
    assert!(
        refused(&[
            "user",
            "entitlement",
            "admin",
            "--product",
            "example-remote",
            "--seats",
            "2"
        ])
        .contains("grant one first")
    );

    // A configured key that is gone stops serve: products trust no other.
    std::fs::remove_file(&key).unwrap();
    let serve = run(&mut instance.command(&["serve"]));
    assert!(!serve.status.success());
    let logs = format!("{}{}", text(&serve.stdout), text(&serve.stderr));
    assert!(
        logs.contains("licence.key_file") && logs.contains("licence keygen"),
        "{logs}"
    );
}

#[tokio::test]
async fn devices_can_be_listed_and_revoked_after_a_confirmation() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let key = "01".repeat(32);
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", instance.db().display()))
        .await
        .unwrap();
    // Ids come from `id_sequences`, as the server allocates them.
    let next_id = |table: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query("UPDATE id_sequences SET last_id = last_id + 1 WHERE name = ?")
                .bind(table)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query_scalar::<_, i64>("SELECT last_id FROM id_sequences WHERE name = ?")
                .bind(table)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let password = next_id("app_passwords").await;
    sqlx::query(
        "INSERT INTO app_passwords (id, user_id, token_hash, label, created_at) \
         VALUES (?, 1, randomblob(32), 'Phone', 0)",
    )
    .bind(password)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO devices (id, user_id, endpoint_id, app_password_id, product, platform, \
         name, registered_at) VALUES (?, 1, ?, ?, 'example-remote', 'android', 'Phone', 0)",
    )
    .bind(next_id("devices").await)
    .bind(vec![1u8; 32])
    .bind(password)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let list = run(&mut instance.command(&["device", "list", "admin"]));
    assert!(list.status.success(), "{}", text(&list.stderr));
    let listed = text(&list.stdout);
    assert!(
        listed.contains(&key) && listed.contains("Phone"),
        "{listed}"
    );
    // Device credentials are not app passwords.
    let passwords = text(&run(&mut instance.command(&["app-password", "list", "admin"])).stdout);
    assert!(!passwords.contains("Phone"), "{passwords}");

    // Without a terminal, only --confirm with the endpoint ID again revokes.
    let unconfirmed = run(&mut instance.command(&["device", "revoke", "admin", &key]));
    assert!(!unconfirmed.status.success());
    assert!(
        text(&unconfirmed.stderr).contains("--confirm"),
        "{}",
        text(&unconfirmed.stderr)
    );
    let wrong = run(&mut instance.command(&[
        "device",
        "revoke",
        "admin",
        &key,
        "--confirm",
        &"02".repeat(32),
    ]));
    assert!(!wrong.status.success());
    let revoked =
        run(&mut instance.command(&["device", "revoke", "admin", &key, "--confirm", &key]));
    assert!(revoked.status.success(), "{}", text(&revoked.stderr));
    assert!(
        text(&revoked.stdout).contains("Revoked Phone."),
        "{}",
        text(&revoked.stdout)
    );
    let again = run(&mut instance.command(&["device", "revoke", "admin", &key, "--confirm", &key]));
    assert!(
        text(&again.stdout).contains("revoked already"),
        "{}",
        text(&again.stdout)
    );
    let listed = text(&run(&mut instance.command(&["device", "list", "admin"])).stdout);
    let row = listed.lines().find(|line| line.contains(&key)).unwrap();
    assert!(!row.trim_end().ends_with('-'), "a revocation time: {row}");
}

#[cfg(unix)]
#[test]
fn serve_answers_health_checks_and_stops_on_sigterm() {
    let instance = Instance::new();
    assert!(instance.init().status.success());

    let mut child = instance
        .command(&["serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let response = wait_for_get(&mut child, instance.addr, "/healthz");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("ok\n"), "{response}");

    let logs = terminate(child);
    assert!(logs.contains("listening"), "{logs}");
    assert!(logs.contains("received SIGTERM"), "{logs}");
    assert!(
        !logs.contains("relay"),
        "the relay is off by default: {logs}"
    );
    assert!(!logs.contains(PASSWORD));
}

#[test]
fn the_relay_command_needs_the_relay_enabled() {
    let instance = Instance::new();
    let output = run(&mut instance.command(&["relay"]));
    assert!(!output.status.success());
    let stderr = text(&output.stderr);
    assert!(stderr.contains("relay.enabled is false"), "{stderr}");
}

#[test]
fn config_check_warns_while_remote_access_needs_no_two_step_verification() {
    let instance = Instance::new();
    instance.enable_relay();
    let check = text(&run(&mut instance.command(&["config", "check"])).stdout);
    assert!(
        check.contains("connect.require_two_factor") && check.contains(" false\n"),
        "{check}"
    );
    assert!(
        check.contains("warning: connect.require_two_factor is false"),
        "{check}"
    );

    let mut config = std::fs::read_to_string(instance.config()).unwrap();
    config.push_str("\n[connect]\nrequire_two_factor = true\n");
    std::fs::write(instance.config(), config).unwrap();
    let check = text(&run(&mut instance.command(&["config", "check"])).stdout);
    assert!(
        !check.contains("warning: connect.require_two_factor"),
        "{check}"
    );
}

#[cfg(unix)]
#[test]
fn serve_runs_the_relay_and_stops_it_on_sigterm() {
    let instance = Instance::new();
    let relay = instance.enable_relay();
    assert!(instance.init().status.success());

    let mut child = instance
        .command(&["serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_get(&mut child, instance.addr, "/healthz");
    // The probe devices use to detect captive portals, which the reverse proxy forwards.
    let probe = wait_for_get(&mut child, relay, "/generate_204");
    assert!(probe.starts_with("HTTP/1.1 204"), "{probe}");
    // A loopback origin serves remote connectivity, whose relay admits the directory's devices.
    let discovery = wait_for_get(&mut child, instance.addr, "/gono/v1/connect");
    assert!(discovery.starts_with("HTTP/1.1 200"), "{discovery}");
    // Without a [connect] table, the development default: no two-step verification needed
    // (plan R10), and a warning that says so.
    assert!(
        discovery.contains("\"two_factor_required\":false"),
        "{discovery}"
    );

    let logs = terminate(child);
    assert!(logs.contains("relay listening"), "{logs}");
    assert!(logs.contains("relay stopped"), "{logs}");
    assert!(logs.contains("remote connectivity enabled"), "{logs}");
    assert!(
        logs.contains("connect.require_two_factor is false"),
        "{logs}"
    );
}

#[cfg(unix)]
#[test]
fn the_relay_runs_alone_without_a_database() {
    let instance = Instance::new();
    let relay = instance.enable_relay();

    let mut child = instance
        .command(&["relay"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let probe = wait_for_get(&mut child, relay, "/generate_204");
    assert!(probe.starts_with("HTTP/1.1 204"), "{probe}");
    assert!(
        http_get(instance.addr, "/healthz").is_none(),
        "the file server must not run"
    );

    let logs = terminate(child);
    assert!(logs.contains("relay listening"), "{logs}");
    assert!(logs.contains("relay stopped"), "{logs}");
    // On a host of its own it cannot read the device directory: the operator is told.
    assert!(logs.contains("relay.allowed_endpoints is empty"), "{logs}");
    assert!(!instance.db().exists(), "no database is created");
}

/// Sends SIGTERM to `child`, waits until it exits successfully and returns its log.
#[cfg(unix)]
fn terminate(child: Child) -> String {
    let mut child = child;
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());

    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "server did not stop after SIGTERM"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().unwrap();
    let logs = text(&output.stdout);
    assert!(output.status.success(), "{logs}\n{}", text(&output.stderr));
    logs
}

/// Polls `GET <path>` on `addr` until it answers.
#[cfg(unix)]
fn wait_for_get(child: &mut Child, addr: SocketAddr, path: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("server exited early with {status}");
        }
        if let Some(response) = http_get(addr, path) {
            return response;
        }
        assert!(
            Instant::now() < deadline,
            "server did not come up on {addr}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn http_get(addr: SocketAddr, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

#[test]
fn s3_keys_and_buckets_can_be_managed() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let ok = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
        text(&output.stdout)
    };
    let fails = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(!output.status.success(), "{args:?} should fail");
        text(&output.stderr)
    };

    let created = ok(&["s3", "bucket", "create", "admin", "photos"]);
    assert!(created.contains("/Buckets/photos"), "{created}");
    assert!(!created.contains("//"), "{created}");
    assert!(
        instance
            .dir
            .path()
            .join("data/files/1/Buckets/photos")
            .is_dir()
    );
    assert!(fails(&["s3", "bucket", "create", "admin", "photos"]).contains("exists"));
    assert!(
        fails(&["s3", "bucket", "create", "admin", "Bad_Name"]).contains("invalid bucket name")
    );

    std::fs::create_dir(instance.dir.path().join("data/files/1/Docs")).unwrap();
    ok(&["s3", "bucket", "bind", "admin", "docs", "/Docs"]);
    assert!(fails(&["s3", "bucket", "bind", "admin", "missing", "/Nope"]).contains("no folder"));
    let buckets = ok(&["s3", "bucket", "list", "admin"]);
    assert!(
        buckets.contains("photos") && buckets.contains("/Docs"),
        "{buckets}"
    );

    let key = ok(&[
        "s3",
        "key",
        "create",
        "admin",
        "--label",
        "app",
        "--bucket",
        "photos:view",
    ]);
    let access_key_id = key
        .lines()
        .find_map(|line| line.strip_prefix("Access key id: "))
        .unwrap_or_else(|| panic!("no access key id:\n{key}"));
    let secret = key
        .lines()
        .find_map(|line| line.strip_prefix("Secret key:"))
        .map(str::trim)
        .unwrap_or_else(|| panic!("no secret:\n{key}"));
    assert_eq!(access_key_id.len(), 20);
    assert_eq!(secret.len(), 40);
    assert!(key.contains("photos:view"), "{key}");
    assert!(key.contains("the S3 API is off"), "{key}");
    assert!(
        fails(&[
            "s3", "key", "create", "admin", "--label", "x", "--bucket", "nope"
        ])
        .contains("no bucket nope")
    );
    let keys = ok(&["s3", "key", "list", "admin"]);
    assert!(
        keys.contains(access_key_id) && !keys.contains(secret),
        "{keys}"
    );
    // S3 keys are not app passwords.
    assert!(!ok(&["app-password", "list", "admin"]).contains("app"));

    let set = ok(&[
        "s3",
        "bucket",
        "set",
        "admin",
        "photos",
        "--anonymous",
        "public-read",
        "--list",
    ]);
    assert!(set.contains("anonymous listing on"), "{set}");
    assert!(set.contains("s3.allow_anonymous = false"), "{set}");
    assert!(
        fails(&[
            "s3",
            "bucket",
            "set",
            "admin",
            "photos",
            "--anonymous",
            "public"
        ])
        .contains("expected private, acl or public-read")
    );

    ok(&["s3", "bucket", "unbind", "admin", "docs"]);
    assert!(
        instance.dir.path().join("data/files/1/Docs").is_dir(),
        "the folder stays"
    );
    ok(&["s3", "key", "delete", "admin", "1"]);
    assert!(fails(&["s3", "key", "delete", "admin", "1"]).contains("no S3 access key"));
}

/// The command line on a MySQL database (only with `GONO_TEST_MYSQL_URL`, see
/// `gono_server_core::db::testing`): `init` needs a database without the schema, `serve` one
/// with it, the password comes from `db.password_file`, and `config check` shows the settings
/// without it.
#[tokio::test]
async fn mysql_installations_are_initialized_and_managed() {
    use gono_server_core::db::{Backend, testing};

    if testing::backend() != Backend::MySql {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let database = testing::config(dir.path()).await.url.unwrap();
    let name = database.path().trim_start_matches('/').to_owned();

    // An account of its own with a password and the privileges docs/deployment.md lists, as
    // an installation has.
    let root = testing::mysql_server().unwrap();
    sqlx::any::install_default_drivers();
    let admin = sqlx::AnyPool::connect(root.as_str()).await.unwrap();
    // The host the server sees the tests connect from, which the account is limited to as an
    // installation's is: 127.0.0.1 (or localhost) for a server on this machine, but the
    // gateway of the container network for CI's MySQL in a service container.
    let host = sqlx::query_scalar::<_, gono_server_core::db::Text>(
        "SELECT SUBSTRING_INDEX(USER(), '@', -1)",
    )
    .fetch_one(&admin)
    .await
    .unwrap()
    .0;
    assert!(
        host.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_')),
        "unexpected client host {host:?}"
    );
    let account = format!("u{}", &name[name.len() - 12..]);
    let secret = "pa'ss w0rd";
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE USER '{account}'@'{host}' IDENTIFIED BY 'pa''ss w0rd'"
    )))
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, ALTER, INDEX, DROP, REFERENCES \
         ON `{name}`.* TO '{account}'@'{host}'"
    )))
    .execute(&admin)
    .await
    .unwrap();
    std::fs::write(dir.path().join("mysql-password"), format!("{secret}\n")).unwrap();

    let mut url = database.clone();
    url.set_username(&account).unwrap();
    let instance = Instance::new();
    let config = std::fs::read_to_string(instance.config()).unwrap().replace(
        "path = \"db/gono-cloud.db\"",
        &format!(
            "backend = \"mysql\"\nurl = \"{url}\"\npassword_file = \"{}\"",
            dir.path().join("mysql-password").display()
        ),
    );
    std::fs::write(instance.config(), config).unwrap();

    let check = run(&mut instance.command(&["config", "check"]));
    assert!(check.status.success(), "{}", text(&check.stderr));
    let shown = text(&check.stdout);
    assert!(
        shown.contains("db.backend") && shown.contains("mysql"),
        "{shown}"
    );
    assert!(shown.contains(url.as_str()), "{shown}");
    assert!(
        !shown.contains("w0rd"),
        "the password is never shown: {shown}"
    );

    let serve = run(&mut instance.command(&["serve"]));
    assert!(!serve.status.success());
    assert!(
        text(&serve.stderr).contains("gono-cloud init"),
        "{}",
        text(&serve.stderr)
    );

    let init = instance.init();
    assert!(init.status.success(), "{}", text(&init.stderr));
    assert!(text(&init.stdout).contains(&format!("MySQL {url}")));
    assert!(!instance.db().exists(), "no SQLite file");
    let again = instance.init();
    assert!(!again.status.success());
    assert!(text(&again.stderr).contains("already contains users"));

    let add = run_with_stdin(
        &mut instance.command(&["user", "add", "alice", "--password-stdin"]),
        &format!("{PASSWORD}\n"),
    );
    assert!(add.status.success(), "{}", text(&add.stderr));
    let list = text(&run(&mut instance.command(&["user", "list"])).stdout);
    assert!(list.contains("admin") && list.contains("alice"), "{list}");

    // A wrong password is refused by MySQL.
    std::fs::write(dir.path().join("mysql-password"), "wrong\n").unwrap();
    let refused = run(&mut instance.command(&["user", "list"]));
    assert!(!refused.status.success());

    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP USER '{account}'@'{host}'"
    )))
    .execute(&admin)
    .await;
}

/// `mandates`: the auto-renewals are listed and shown, and an admin cancels one at a channel
/// that is not configured, which a running server asks again; the audit log names the command
/// line.
#[tokio::test]
async fn auto_renewals_are_listed_shown_and_cancelled() {
    use gono_server_core::{
        config::DbConfig,
        db::{self, OpenMode},
        mandates::{self, NewMandate, Pays, Signed},
    };

    let instance = Instance::new();
    assert!(instance.init().status.success());
    let shown = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(output.status.success(), "{}", text(&output.stderr));
        text(&output.stdout)
    };
    let refused = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(!output.status.success(), "{}", text(&output.stdout));
        text(&output.stderr)
    };
    assert!(shown(&["mandates", "list"]).contains("No auto-renewals."));

    // A signed mandate of admin, as a checkout leaves one.
    let pool = db::connect(&DbConfig::sqlite(instance.db()), OpenMode::MustExist)
        .await
        .unwrap();
    let now = db::unix_now();
    let mandate = mandates::create(
        &pool,
        &NewMandate {
            user_id: 1,
            product: "example-app",
            plan: "month",
            currency: "CNY",
            price: 1000,
            channel: "gone-pay",
            method: None,
            trial: None,
            pays: Pays::Plan,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    let Signed::Active(mandate) = mandates::signed(&pool, mandate.id, "C-1", now)
        .await
        .unwrap()
    else {
        panic!("not signed");
    };
    pool.close().await;
    let id = mandate.id.to_string();

    let listed = shown(&["mandates", "list"]);
    for part in [
        mandate.number.as_str(),
        "admin",
        "example-app month",
        "10.00 CNY",
        "active",
        "gone-pay",
    ] {
        assert!(listed.contains(part), "{part} is missing: {listed}");
    }
    assert!(
        shown(&["mandates", "list", "--account", "admin", "--state", "ended"])
            .contains("No auto-renewals.")
    );
    assert!(shown(&["mandates", "list", "--account", "admin"]).contains(&mandate.number));
    assert!(refused(&["mandates", "list", "--state", "paused"]).contains("--state is"));
    assert!(refused(&["mandates", "list", "--account", "nobody"]).contains("no account nobody"));
    for given in [id.as_str(), mandate.number.as_str()] {
        let one = shown(&["mandates", "show", given]);
        assert!(one.contains("State:     active"), "{one}");
        assert!(one.contains("Channel:   gone-pay (C-1)"), "{one}");
        assert!(one.contains("Paid until:"), "{one}");
    }
    assert!(refused(&["mandates", "show", "99"]).contains("there is no mandate 99"));

    let cancelled = shown(&["mandates", "cancel", &mandate.number]);
    assert!(
        cancelled.contains(&format!("Cancelled mandate {id} of admin"))
            && cancelled.contains("did not confirm it yet"),
        "{cancelled}"
    );
    assert!(refused(&["mandates", "cancel", &id]).contains("is cancelled already"));
    let one = shown(&["mandates", "show", &id]);
    assert!(one.contains("State:     cancelled"), "{one}");
    assert!(one.contains("(admin)"), "{one}");
    assert!(one.contains("asked again from"), "{one}");

    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", instance.db().display()))
        .await
        .unwrap();
    let actors: Vec<String> =
        sqlx::query_scalar("SELECT actor FROM audit_log WHERE kind = 'mandate.cancelled'")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    assert_eq!(actors, ["cli"]);
}

#[test]
fn billing_accounts_are_listed_across_products() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let shown = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(output.status.success(), "{}", text(&output.stderr));
        text(&output.stdout)
    };
    let mut config = std::fs::read_to_string(instance.config()).unwrap();
    config.push_str(
        r#"
[licence]
key_id = "test-1"

[products.drive]
name = "Drive"
class = "licence-only"
services = ["files", "webdav", "s3"]

[products.drive.plans.month]
months = 1

[products.drive.plans.credits-50]
credits = true

[products.drive.sale.prices.CNY]
credits-50 = "50"

[products.drive.meters.download_bytes]
unit = "1 GB"
prices.CNY = "0.50"

[products.relay-pack]
name = "Relay pack"
class = "licence-only"
services = ["relay"]

[products.relay-pack.plans.credits-10]
credits = true

[products.relay-pack.sale.prices.USD]
credits-10 = "10"

[products.relay-pack.meters.relay_bytes]
unit = "1 GB"
prices.USD = "1"
"#,
    );
    std::fs::write(instance.config(), config).unwrap();

    // Credits are bought, not granted as time.
    let refused = run(&mut instance.command(&[
        "user",
        "entitlement",
        "admin",
        "--product",
        "drive",
        "--grant",
        "credits-50",
    ]));
    assert!(!refused.status.success());
    assert!(
        text(&refused.stderr).contains("drive has no plan \"credits-50\"; its plans are month"),
        "{}",
        text(&refused.stderr)
    );

    assert!(shown(&["user", "billing", "admin"]).contains("admin has no billing account."));
    let created = shown(&["org", "create", "Acme", "--payer", "admin"]);
    let holder = created
        .trim_end()
        .rsplit(' ')
        .next()
        .unwrap()
        .trim_end_matches('.')
        .to_owned();
    shown(&[
        "org",
        "billing",
        "Acme",
        "--product",
        "drive",
        "--currency",
        "CNY",
        "--postpaid",
        "on",
        "--cap",
        "500",
    ]);
    shown(&[
        "org",
        "billing",
        "Acme",
        "--product",
        "relay-pack",
        "--currency",
        "USD",
    ]);
    // Each product's billing account, in its own currency and on its own terms.
    let listed = shown(&["user", "billing", &holder]);
    let line = |product: &str| {
        listed
            .lines()
            .find(|line| line.starts_with(product))
            .unwrap_or_else(|| panic!("{product} in {listed}"))
            .split_whitespace()
            .collect::<Vec<_>>()
    };
    assert!(listed.starts_with("PRODUCT"), "{listed}");
    assert_eq!(
        line("drive"),
        ["drive", "CNY", "0.00", "postpaid", "500.00", "-", "-"]
    );
    assert_eq!(
        line("relay-pack"),
        ["relay-pack", "USD", "0.00", "prepaid", "-", "-", "-"]
    );
}

#[test]
fn organizations_are_managed_from_the_command_line() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let shown = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(output.status.success(), "{}", text(&output.stderr));
        text(&output.stdout)
    };
    let refused = |args: &[&str]| {
        let output = run(&mut instance.command(args));
        assert!(!output.status.success(), "{}", text(&output.stdout));
        text(&output.stderr)
    };
    let add = run_with_stdin(
        &mut instance.command(&["user", "add", "bob", "--password-stdin"]),
        &format!("{PASSWORD}\n"),
    );
    assert!(add.status.success(), "{}", text(&add.stderr));
    let mut config = std::fs::read_to_string(instance.config()).unwrap();
    config.push_str(
        "\n[products.team]\nname = \"Team App\"\nclass = \"licence-only\"\n\
         organizations = true\nseats = 2\n\n\
         [products.team.plans.month]\nmonths = 1\n",
    );
    std::fs::write(instance.config(), config).unwrap();

    assert!(shown(&["org", "list"]).contains("No organizations."));
    let created = shown(&["org", "create", "Acme", "--payer", "admin"]);
    assert!(
        created.contains("Created organization 1 (Acme); its holder account is org-1-"),
        "{created}"
    );
    assert!(
        refused(&["org", "create", "Other", "--payer", "admin"])
            .contains("belongs to an organization already")
    );
    let holder = created
        .trim_end()
        .rsplit(' ')
        .next()
        .unwrap()
        .trim_end_matches('.')
        .to_owned();
    // The holder is no account to sign in with: it does not show among the users.
    assert!(!shown(&["user", "list"]).contains(&holder));

    // The organization holds the product; a member gets a seat.
    shown(&[
        "user",
        "entitlement",
        &holder,
        "--product",
        "team",
        "--grant",
        "month",
    ]);
    assert!(
        refused(&["org", "assign", "Acme", "bob", "--product", "team"])
            .contains("not a member of the organization")
    );
    assert!(shown(&["org", "set-payer", "Acme", "bob"]).contains("bob pays for Acme now."));
    assert!(
        shown(&["org", "assign", "1", "admin", "--product", "team"])
            .contains("admin has a seat of team of Acme.")
    );
    let show = shown(&["org", "show", "Acme"]);
    for part in ["Organization 1: Acme", "Payer:     bob", "1 of 2", "payer"] {
        assert!(show.contains(part), "{part} in {show}");
    }
    assert!(
        show.lines()
            .any(|line| line.starts_with("admin") && line.trim_end().ends_with("team")),
        "{show}"
    );
    assert!(
        shown(&["org", "unassign", "Acme", "admin", "--product", "team"])
            .contains("Took back the seat of team from admin.")
    );
    // The seat stays in the history of the organization and of the account.
    let show = shown(&["org", "show", "Acme"]);
    assert!(
        show.lines().any(|line| line.starts_with("MEMBER")
            && line.contains("FROM")
            && line.contains("ENDED")),
        "{show}"
    );
    assert!(
        show.lines()
            .any(|line| line.starts_with("admin") && line.trim_end().ends_with("taken_back")),
        "{show}"
    );
    assert!(shown(&["org", "history", "bob"]).contains("bob held no seat of an organization."));
    assert!(shown(&["org", "remove", "Acme", "admin"]).contains("Removed admin from Acme."));
    assert!(refused(&["org", "remove", "Acme", "bob"]).contains("the payer cannot leave"));
    // Postpaid billing needs a product with meters.
    assert!(
        refused(&["org", "billing", "Acme", "--currency", "CNY"]).contains("no product has meters")
    );
    assert!(
        refused(&[
            "org",
            "billing",
            "Acme",
            "--product",
            "team",
            "--currency",
            "CNY"
        ])
        .contains("team is not a product with meters")
    );
    // The payer is not deleted while it pays.
    assert!(refused(&["user", "delete", "bob"]).contains("Acme"));

    assert!(refused(&["org", "dissolve", "Acme"]).contains("--yes"));
    assert!(shown(&["org", "dissolve", "Acme", "--yes"]).contains("Dissolved Acme."));
    assert!(shown(&["org", "list"]).contains("No organizations."));
    let history = shown(&["org", "history", "admin"]);
    assert!(
        history
            .lines()
            .any(|line| line.starts_with("1 ") && line.contains("Acme") && line.contains("team")),
        "{history}"
    );
    assert!(history.contains("taken_back"), "{history}");
}

/// The checksums sqlx recorded for the SQLite migrations 1 to 7 of 3.3.0.
const MIGRATIONS_OF_3_3_0: [(i64, &str); 7] = [
    (
        1,
        "125b02652d4b67ff1e27ea8ea73e39c7ece5ed4777d6d83e9f12ff01bfa56a5418f6d67e2ffd96af8fa2d24e3e7696ef",
    ),
    (
        2,
        "c217d39ddcbbffbab390ceea69b41fe63b84632fe9e18813586af3ab0e7bdcbe93818cac8f9dad375ec3e447ef1a1c3f",
    ),
    (
        3,
        "455085f00b753af390e83ae0a2d84b339d1f76e41c8f00f39ffc745bfe1d7519236f88dbab18dd111559ebe7b8203e29",
    ),
    (
        4,
        "0e97c8abe827e16ed9697ca4c9bcf3490772e08f7f5bd435b24e67efdb95882567d87c4e230246078ba35414ca0fa7e5",
    ),
    (
        5,
        "f93e294cd29aaae714ba0d123ba3061cd031b4e547e2f24075b1908b48930657da4ad4bc3b8d43e1eec2b538bed514e2",
    ),
    (
        6,
        "594b18fad6d3273fc3c21b3aaca9235f3dc7025c3f7bf460b2179fb5830d7c7ee993c54573ed4b1bbc6b0b7c86108c04",
    ),
    (
        7,
        "cea56e701aa68876dcb7479b4e9cf15e8710444b7b03db3532ea79fe32b7feb4597d994c80a7e5581ed010aea43d3a35",
    ),
];

/// Records `migrations` (versions and hex checksums) as applied at the instance's database,
/// as sqlx records them, creating the database and sqlx's table where they are missing.
async fn record_migrations(instance: &Instance, migrations: &[(i64, &str)]) {
    std::fs::create_dir_all(instance.db().parent().unwrap()).unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(instance.db())
        .create_if_missing(true);
    let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS _sqlx_migrations (version BIGINT PRIMARY KEY, \
         description TEXT NOT NULL, installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, \
         success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    for (version, checksum) in migrations {
        let checksum: Vec<u8> = (0..checksum.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&checksum[at..at + 2], 16).unwrap())
            .collect();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, \
             execution_time) VALUES (?, 'recorded', TRUE, ?, 0)",
        )
        .bind(version)
        .bind(checksum)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;
}

/// The latest migration the instance's database met.
async fn latest_migration(instance: &Instance) -> i64 {
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", instance.db().display()))
        .await
        .unwrap();
    let latest = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    latest
}

/// The tables of the instance's database.
async fn tables(instance: &Instance) -> Vec<String> {
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", instance.db().display()))
        .await
        .unwrap();
    let tables =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    tables
}

/// `config check --database`, `serve`, a command that migrates and `init` all refuse the
/// database with a message that has `expected`.
fn refused_everywhere(instance: &Instance, expected: &str) {
    for args in [
        &["config", "check", "--database"][..],
        &["serve"],
        &["user", "list"],
    ] {
        let output = run(&mut instance.command(args));
        let stderr = text(&output.stderr);
        assert!(!output.status.success(), "{args:?} ran");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }
    let output = instance.init();
    assert!(!output.status.success(), "init ran");
    let stderr = text(&output.stderr);
    assert!(stderr.contains(expected), "init: {stderr}");
}

/// 4.0 started the database schema anew: a database of 3.x is refused, with what to do, by
/// everything that would open it, and nothing changes it.
#[tokio::test]
async fn a_database_of_3_x_is_refused_before_anything_changes() {
    let instance = Instance::new();
    std::fs::create_dir_all(instance.dir.path().join("data")).unwrap();
    record_migrations(&instance, &MIGRATIONS_OF_3_3_0).await;
    refused_everywhere(&instance, "created by Gono Cloud 3.x or earlier");
    refused_everywhere(&instance, "\"Upgrading from 3.x\" in docs/deployment.md");
    assert_eq!(latest_migration(&instance).await, 7, "nothing migrated");
    assert_eq!(tables(&instance).await, ["_sqlx_migrations"]);
}

/// A database that a newer release migrated (an older release installed over it) is refused
/// before anything changes: `config check --database`, which the installer runs before it stops
/// the running server, says so, and the server is not stopped for a release that cannot start.
#[tokio::test]
async fn a_database_a_newer_release_migrated_is_refused_before_anything_changes() {
    let instance = Instance::new();
    assert!(instance.init().status.success());
    let output = run(&mut instance.command(&["config", "check", "--database"]));
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        text(&output.stdout).contains("Database OK"),
        "{}",
        text(&output.stdout)
    );
    let newest = latest_migration(&instance).await;
    let newer = newest + 1000;
    let checksum = "00".repeat(48);
    record_migrations(&instance, &[(newer, &checksum)]).await;
    refused_everywhere(
        &instance,
        &format!("migrated by a newer release of Gono Cloud (migration {newer}"),
    );
    assert_eq!(latest_migration(&instance).await, newer);
}
