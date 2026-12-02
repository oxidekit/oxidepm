//! Import Procfiles through the CLI and load the generated config.

mod common;

use common::TestHome;
use oxidepm_core::{ConfigFile, Runtime};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::symlink;

const CONFIG: &str = "oxidepm.config.toml";

fn test_home() -> TestHome {
    TestHome {
        dir: tempfile::Builder::new().prefix("shop-").tempdir().unwrap(),
    }
}

#[test]
fn imports_a_procfile_with_a_non_utf8_file_name() {
    let home = test_home();
    let name = OsString::from_vec(b"Procfile-\xff".to_vec());
    fs::write(home.path().join(&name), "web: /bin/true\n").unwrap();

    let out = home
        .cmd()
        .args(["import", "procfile", "--project", "shop", "--stdout"])
        .arg(name)
        .assert()
        .success();
    let stdout = std::str::from_utf8(&out.get_output().stdout).unwrap();
    let config = ConfigFile::from_toml(stdout).unwrap();
    assert_eq!(config.apps[0].name, "shop-web");
}

#[test]
fn prefers_procfile_dev_and_numbers_entries_in_file_order() {
    let home = test_home();
    fs::write(home.path().join("Procfile"), "other: /bin/true\n").unwrap();
    fs::write(
        home.path().join("Procfile.dev"),
        "  # comment\r\n\r\n web : bin/rails server -p $PORT\r\njobs: bin/jobs --queue=one:two\r\ncss: bin/watch\r\n",
    )
    .unwrap();

    let out = home.cmd().args(["import", "procfile"]).assert().success();
    let project = home.path().file_name().unwrap().to_str().unwrap();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    assert!(stdout.contains("oxidepm start"));
    assert!(stdout.contains(&format!("oxidepm stop @{project}")));
    assert!(!home.socket().exists());

    let specs = ConfigFile::load(&home.path().join(CONFIG))
        .unwrap()
        .into_specs(home.path())
        .unwrap();
    assert_eq!(specs.len(), 3);
    for (spec, (name, port, command)) in specs.iter().zip([
        ("web", 3000, "exec bin/rails server -p $PORT"),
        ("jobs", 3100, "exec bin/jobs --queue=one:two"),
        ("css", 3200, "exec bin/watch"),
    ]) {
        assert_eq!(spec.name, format!("{project}-{name}"));
        assert_eq!(spec.tags, [project]);
        assert_eq!(spec.cwd, home.path().canonicalize().unwrap());
        assert_eq!(spec.mode, Runtime::CMD);
        assert_eq!(spec.command, "/bin/sh");
        assert_eq!(spec.args, ["-c", command]);
        assert_eq!(spec.port, Some(port));
        assert_eq!(spec.env["PORT"], port.to_string());
        assert_eq!(spec.kill_timeout_ms, 10_000);
    }
}

#[test]
fn stdout_uses_procfile_by_default_and_only_references_dotenv() {
    let home = test_home();
    fs::write(home.path().join("Procfile"), "jobs: ./worker\n").unwrap();
    fs::write(home.path().join(".env"), "TOKEN=fixture-secret\n").unwrap();
    fs::write(home.path().join(CONFIG), "existing config\n").unwrap();

    let out = home
        .cmd()
        .args(["import", "procfile", "--stdout", "--project", "shop"])
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    assert!(!stdout.contains("fixture-secret"));
    let config = ConfigFile::from_toml(&stdout).unwrap();
    assert_eq!(config.apps[0].env_file.as_deref(), Some(".env"));
    assert_eq!(config.apps[0].env["PORT"], "5000");
    let specs = config.into_specs(home.path()).unwrap();
    assert_eq!(specs[0].name, "shop-jobs");
    assert_eq!(specs[0].env["TOKEN"], "fixture-secret");
    assert_eq!(
        fs::read_to_string(home.path().join(CONFIG)).unwrap(),
        "existing config\n"
    );
}

#[test]
fn refuses_overwrite_unless_forced() {
    let home = test_home();
    let project = home.path().join("nested project");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("MyProcfile"),
        "jobs: ./worker\nweb: ./server\n",
    )
    .unwrap();
    let config_path = project.join(CONFIG);
    fs::write(&config_path, "existing config\n").unwrap();
    let args = [
        "import",
        "procfile",
        "nested project/MyProcfile",
        "--project",
        "shop",
        "--port",
        "9000",
    ];
    home.cmd().args(args).assert().failure();
    assert_eq!(
        fs::read_to_string(&config_path).unwrap(),
        "existing config\n"
    );
    home.cmd().args(args).arg("--force").assert().success();
    let config = ConfigFile::load(&config_path).unwrap();
    assert_eq!(config.apps[0].port, Some(9000));
    assert_eq!(config.apps[1].port, Some(9100));
    assert!(config.apps[0].env_file.is_none());
    assert!(!home.path().join(CONFIG).exists());
}

#[test]
fn preserves_shell_operators_and_command_text() {
    let home = test_home();
    let commands = [
        (r#"ruby ./app.rb "$PORT""#, r#"exec ruby ./app.rb "$PORT""#),
        ("echo one; echo two", "echo one; echo two"),
        ("echo & wait", "echo & wait"),
        ("echo | cat", "echo | cat"),
        ("cat < file", "cat < file"),
        ("echo > file", "echo > file"),
        ("echo `date`", "echo `date`"),
        ("echo $(date)", "echo $(date)"),
        (r#"echo "$(date)""#, r#"echo "$(date)""#),
        ("true && echo ok", "true && echo ok"),
        ("false || echo ok", "false || echo ok"),
        ("X=1 ./worker", "X=1 ./worker"),
        ("cd ./app", "cd ./app"),
        (r#"echo '; & | < > ` $('"#, r#"exec echo '; & | < > ` $('"#),
        (r"echo a\;b", r"exec echo a\;b"),
        (r"echo last\ ", r"exec echo last\ "),
    ];
    let lines: String = commands
        .iter()
        .enumerate()
        .map(|(i, (line, _))| format!("job{i}: {line}\n"))
        .collect();
    fs::write(home.path().join("Procfile"), lines).unwrap();
    let out = home
        .cmd()
        .args(["import", "procfile", "--stdout"])
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&out.get_output().stdout);
    let config = ConfigFile::from_toml(&stdout).unwrap();
    assert_eq!(config.apps.len(), commands.len());
    for (app, (_, expected)) in config.apps.iter().zip(commands) {
        assert_eq!(app.args, ["-c", expected]);
    }
}

#[test]
fn reports_invalid_entries_with_line_numbers() {
    let home = test_home();
    for (bad_line, diagnostic) in [
        ("web: /bin/true", "duplicate"),
        ("bad name: /bin/true", "name"),
        ("jobs:   ", "empty command"),
        ("missing separator", "name: command"),
        ("jobs: echo \0", "NUL"),
    ] {
        fs::write(
            home.path().join("Procfile"),
            format!("web: /bin/true\n\n# comment\n{bad_line}\n"),
        )
        .unwrap();
        let out = home.cmd().args(["import", "procfile"]).assert().failure();
        let stderr = String::from_utf8_lossy(&out.get_output().stderr);
        assert!(
            stderr.contains("line 4") && stderr.contains(diagnostic),
            "{stderr}"
        );
        assert!(!home.path().join(CONFIG).exists());
    }
}

#[test]
fn rejects_oversized_and_linked_procfiles() {
    let home = test_home();
    let procfile = home.path().join("Procfile");
    let mut content = "web: /bin/true\n#".to_string();
    content.push_str(&"x".repeat(64 * 1024 - content.len()));
    fs::write(&procfile, &content).unwrap();
    home.cmd()
        .args(["import", "procfile", "--stdout"])
        .assert()
        .success();

    content.push('x');
    fs::write(&procfile, &content).unwrap();
    let out = home.cmd().args(["import", "procfile"]).assert().failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr);
    assert!(
        stderr.contains("64 KiB") && stderr.contains("line 2"),
        "{stderr}"
    );

    let dev = home.path().join("Procfile.dev");
    symlink("missing", &dev).unwrap();
    let out = home.cmd().args(["import", "procfile"]).assert().failure();
    assert!(String::from_utf8_lossy(&out.get_output().stderr).contains("symbolic link"));
    fs::remove_file(&dev).unwrap();
    symlink(&procfile, &dev).unwrap();
    let out = home
        .cmd()
        .args(["import", "procfile", "Procfile.dev"])
        .assert()
        .failure();
    assert!(String::from_utf8_lossy(&out.get_output().stderr).contains("symbolic link"));
    assert!(!home.path().join(CONFIG).exists());
}

#[test]
fn rejects_invalid_project_names_and_port_overflow() {
    let home = test_home();
    fs::write(
        home.path().join("Procfile"),
        "web: ./server\nworker: ./worker\n",
    )
    .unwrap();
    for (option, value, diagnostic) in [
        ("--project", "bad/project", "project name"),
        ("--port", "0", "1..=65535"),
        ("--port", "65500", "line 2"),
    ] {
        let out = home
            .cmd()
            .args(["import", "procfile", option, value])
            .assert()
            .failure();
        let stderr = String::from_utf8_lossy(&out.get_output().stderr);
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
    assert!(!home.path().join(CONFIG).exists());
}
