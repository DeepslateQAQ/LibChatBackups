use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn historical(name: &str) -> PathBuf {
    fixtures().join("historical").join(name)
}

fn os(value: impl AsRef<OsStr>) -> OsString {
    value.as_ref().to_os_string()
}

fn copy_fixture(directory: &Path, name: &str) -> PathBuf {
    copy_as(directory, name, name)
}

fn copy_as(directory: &Path, from: &str, to: &str) -> PathBuf {
    let destination = directory.join(to);
    fs::copy(historical(from), &destination).unwrap();
    destination
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn args(items: &[OsString]) -> Vec<OsString> {
    std::iter::once(OsString::from("lcb"))
        .chain(items.iter().cloned())
        .collect()
}

fn run(items: &[OsString]) -> i32 {
    // TERM=dumb keeps run() non-interactive even when the test harness
    // inherits a terminal on stdin and stdout.
    static TERM: std::sync::Once = std::sync::Once::new();
    TERM.call_once(|| std::env::set_var("TERM", "dumb"));
    lcb_cli::run(args(items))
}

fn run_interactive(items: &[OsString], input: &[u8]) -> (i32, String, String) {
    let mut source = Cursor::new(input.to_vec());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = lcb_cli::run_with(args(items), &mut source, &mut out, &mut err, true);
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

struct Captured {
    code: i32,
    stdout: String,
    stderr: String,
}

fn lcb_binary(items: &[&str], cwd: Option<&Path>) -> Captured {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lcb"));
    command
        .args(items)
        .env("TERM", "dumb")
        .stdin(Stdio::null());
    if let Some(directory) = cwd {
        command.current_dir(directory);
    }
    let output = command.output().expect("run lcb binary");
    Captured {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn path(value: &Path) -> &str {
    value.to_str().expect("temporary path is UTF-8")
}

#[test]
fn explicit_output_succeeds_with_summary_and_stderr_reports() {
    let directory = TempDir::new().unwrap();
    let output = directory.path().join("out.zip");
    let source = historical("room31.zip");
    let captured = lcb_binary(
        &[
            path(&source),
            "--to",
            "kelivo",
            "-o",
            path(&output),
        ],
        None,
    );
    assert_eq!(captured.code, 0, "stderr: {}", captured.stderr);
    assert!(output.exists());
    assert!(captured.stdout.contains("转换完成"));
    assert!(captured.stderr.contains("加密: 无"));
    assert!(captured.stderr.contains("覆盖范围:"));
    assert!(captured.stderr.contains("损失提示"));
    assert!(captured.stderr.contains("损失[workspace]"));
}

#[test]
fn library_run_writes_and_returns_zero() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "kelivo-json1.zip");
    let output = directory.path().join("library.zip");
    let code = run(&[
        os(&source),
        os("--to"),
        os("rikkahub"),
        os("-o"),
        os(&output),
    ]);
    assert_eq!(code, 0);
    assert!(output.exists());
}

#[test]
fn default_output_names_cover_files_directories_legacy_and_encryption() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "kelivo-json1.zip");

    assert_eq!(run(&[os(&source), os("--to"), os("rikkahub")]), 0);
    assert!(directory.path().join("kelivo-json1.rikkahub.zip").exists());

    assert_eq!(
        run(&[os(&source), os("--to"), os("rikkahub"), os("--legacy")]),
        0
    );
    assert!(directory
        .path()
        .join("kelivo-json1.rikkahub.legacy.zip")
        .exists());

    let input_directory = directory.path().join("chatgpt-parts");
    copy_tree(&fixtures().join("chatgpt-parts"), &input_directory);
    assert_eq!(
        run(&[os(&input_directory), os("--to"), os("kelivo")]),
        0
    );
    assert!(directory.path().join("chatgpt-parts.kelivo.zip").exists());

    let password = directory.path().join("password.txt");
    fs::write(&password, b"secret\n").unwrap();
    assert_eq!(
        run(&[
            os(&source),
            os("--to"),
            os("kelivo"),
            os("--output-password-file"),
            os(&password),
        ]),
        0
    );
    assert!(directory.path().join("kelivo-json1.kelivo.kbackup").exists());
}

#[test]
fn usage_errors_exit_two_without_touching_outputs() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "kelivo-json1.zip");

    assert_eq!(run(&[]), 2);
    assert_eq!(run(&[os("--to"), os("kelivo")]), 2);
    assert_eq!(run(&[os(&source)]), 2);
    assert_eq!(
        run(&[
            os(&directory.path().join("missing.zip")),
            os("--to"),
            os("kelivo"),
        ]),
        2
    );
    assert_eq!(
        run(&[os(&source), os("--to"), os("chatgpt")]),
        2
    );
    assert_eq!(
        run(&[os(&source), os("--to"), os("not-a-format")]),
        2
    );
    assert_eq!(
        run(&[
            os(&source),
            os("--to"),
            os("cherry-studio"),
            os("--legacy"),
        ]),
        2
    );

    let password = directory.path().join("password.txt");
    fs::write(&password, b"secret\n").unwrap();
    assert_eq!(
        run(&[
            os(&source),
            os("--to"),
            os("kelivo"),
            os("--encryption"),
            os("aes256gcm"),
        ]),
        2
    );
    assert_eq!(
        run(&[
            os(&source),
            os("--to"),
            os("kelivo"),
            os("--allow-plaintext"),
            os("--output-password-file"),
            os(&password),
            os("-o"),
            os(&directory.path().join("mutual.zip")),
        ]),
        2
    );

    let existing = directory.path().join("existing.zip");
    fs::write(&existing, b"original").unwrap();
    assert_eq!(
        run(&[
            os(&source),
            os("--to"),
            os("kelivo"),
            os("-o"),
            os(&existing),
        ]),
        2
    );
    assert_eq!(fs::read(&existing).unwrap(), b"original");

    for target in ["chatgpt", "deepseek", "xai", "claude"] {
        assert_eq!(run(&[os(&source), os("--to"), os(target)]), 2);
    }
}

#[test]
fn merge_into_requires_the_target_format() {
    let directory = TempDir::new().unwrap();
    let source = historical("kelivo-json1.zip");
    let base = historical("room31.zip");
    let output = directory.path().join("merged.zip");
    let captured = lcb_binary(
        &[
            path(&source),
            "--to",
            "kelivo",
            "--merge-into",
            path(&base),
            "-o",
            path(&output),
        ],
        None,
    );
    assert_eq!(captured.code, 2, "stderr: {}", captured.stderr);
    assert!(!output.exists());
    assert!(captured.stderr.contains("merge-into"));
}

#[test]
fn merge_into_matching_base_is_passed_to_prepare() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "kelivo-json1.zip");
    let before = fs::read(&source).unwrap();
    let base = historical("kelivo-json1.zip");
    let output = directory.path().join("merged.zip");
    let code = run(&[
        os(&source),
        os("--to"),
        os("kelivo"),
        os("--merge-into"),
        os(&base),
        os("-o"),
        os(&output),
    ]);
    assert_eq!(code, 0);
    assert!(output.exists());
    assert_eq!(fs::read(&source).unwrap(), before);
}

#[test]
fn force_replaces_output_and_forwards_from_and_credential_options() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "kelivo-json1.zip");
    let output = directory.path().join("out.zip");
    fs::write(&output, b"old").unwrap();
    let captured = lcb_binary(
        &[
            path(&source),
            "--to",
            "kelivo",
            "--from",
            "kelivo",
            "--exclude-credentials",
            "--force",
            "-o",
            path(&output),
        ],
        None,
    );
    assert_eq!(captured.code, 0, "stderr: {}", captured.stderr);
    assert_ne!(fs::read(&output).unwrap(), b"old");
    assert!(captured.stderr.contains("仅替换已有输出"));

    let wrong = directory.path().join("wrong.zip");
    let code = run(&[
        os(&source),
        os("--to"),
        os("kelivo"),
        os("--from"),
        os("cuplivo"),
        os("-o"),
        os(&wrong),
    ]);
    assert_eq!(code, 1);
    assert!(!wrong.exists());
}

#[test]
fn strict_loss_exits_one_without_publishing() {
    let directory = TempDir::new().unwrap();
    let source = historical("room31.zip");
    let output = directory.path().join("strict.zip");
    let captured = lcb_binary(
        &[
            path(&source),
            "--to",
            "kelivo",
            "--strict",
            "-o",
            path(&output),
        ],
        None,
    );
    assert_eq!(captured.code, 1, "stderr: {}", captured.stderr);
    assert!(!output.exists());
    assert!(!captured.stdout.contains("转换完成"));
    assert!(captured.stderr.contains("convert.lossy"));
    assert!(captured.stderr.contains("损失["));
}

#[test]
fn corrupt_input_exits_one() {
    let directory = TempDir::new().unwrap();
    let source = directory.path().join("broken.zip");
    fs::write(&source, b"not a zip archive").unwrap();
    let output = directory.path().join("out.zip");
    let captured = lcb_binary(
        &[
            path(&source),
            "--to",
            "kelivo",
            "-o",
            path(&output),
        ],
        None,
    );
    assert_eq!(captured.code, 1);
    assert!(!output.exists());
    assert!(!captured.stdout.contains("转换完成"));
}

#[test]
fn password_files_strip_one_newline_and_enforce_plaintext_rules() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "kelivo-json1.zip");
    let password = directory.path().join("password.txt");
    fs::write(&password, b"secret\n").unwrap();
    let encrypted = directory.path().join("encrypted.kbackup");

    let captured = lcb_binary(
        &[
            path(&source),
            "--to",
            "kelivo",
            "--output-password-file",
            path(&password),
            "-o",
            path(&encrypted),
        ],
        None,
    );
    assert_eq!(captured.code, 0, "stderr: {}", captured.stderr);
    assert!(encrypted.exists());
    assert!(captured.stderr.contains("加密: aes256gcm"));
    assert!(!captured.stdout.contains("secret"));
    assert!(!captured.stderr.contains("secret"));

    let plain = directory.path().join("plain.zip");
    assert_eq!(
        run(&[
            os(&encrypted),
            os("--to"),
            os("rikkahub"),
            os("--allow-plaintext"),
            os("-o"),
            os(&plain),
        ]),
        2
    );
    assert_eq!(
        run(&[
            os(&encrypted),
            os("--to"),
            os("rikkahub"),
            os("--password-file"),
            os(&password),
            os("-o"),
            os(&plain),
        ]),
        2
    );
    assert_eq!(
        run(&[
            os(&encrypted),
            os("--to"),
            os("rikkahub"),
            os("--password-file"),
            os(&password),
            os("--allow-plaintext"),
            os("-o"),
            os(&plain),
        ]),
        0
    );
    assert!(plain.exists());

    // Two trailing newlines leave one in the password, so decryption fails:
    // exactly one newline was removed, not all of them.
    let two_newlines = directory.path().join("password2.txt");
    fs::write(&two_newlines, b"secret\n\n").unwrap();
    let wrong = directory.path().join("wrong.zip");
    assert_eq!(
        run(&[
            os(&encrypted),
            os("--to"),
            os("rikkahub"),
            os("--password-file"),
            os(&two_newlines),
            os("--allow-plaintext"),
            os("-o"),
            os(&wrong),
        ]),
        1
    );
    assert!(!wrong.exists());
}

#[test]
fn deprecated_subcommands_are_hidden_and_warn_once() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "room31.zip");
    let output = directory.path().join("old.zip");
    let captured = lcb_binary(
        &[
            "to-kelivo",
            path(&source),
            path(&output),
        ],
        None,
    );
    assert_eq!(captured.code, 0, "stderr: {}", captured.stderr);
    assert!(output.exists());
    assert_eq!(captured.stderr.matches("已弃用").count(), 1);
    assert!(captured.stderr.contains("lcb SOURCE --to kelivo"));

    let kelivo_source = copy_fixture(directory.path(), "kelivo-json1.zip");
    let rikka_output = directory.path().join("old-rikka.zip");
    let captured = lcb_binary(
        &[
            "to-rikkahub",
            path(&kelivo_source),
            path(&rikka_output),
        ],
        None,
    );
    assert_eq!(captured.code, 0, "stderr: {}", captured.stderr);
    assert!(rikka_output.exists());
    assert_eq!(captured.stderr.matches("已弃用").count(), 1);
    assert!(captured.stderr.contains("lcb SOURCE --to rikkahub"));

    let help = lcb_binary(&["--help"], None);
    assert_eq!(help.code, 0);
    assert!(help.stdout.contains("Usage:"));
    assert!(help.stdout.contains("--to"));
    assert!(!help.stdout.contains("to-rikkahub"));
    assert!(!help.stdout.contains("to-kelivo"));

    let help_with_source = lcb_binary(&["missing.zip", "--help"], None);
    assert_eq!(help_with_source.code, 0);
    assert!(help_with_source.stdout.contains("Usage:"));

    let version = lcb_binary(&["--version"], None);
    assert_eq!(version.code, 0);
    assert!(version.stdout.contains("lcb"));
    assert!(version.stdout.contains("version"));

    let rikkelivo = Command::new(env!("CARGO_BIN_EXE_rikkelivo"))
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(rikkelivo.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&rikkelivo.stdout);
    assert!(stdout.contains("rikkelivo"));
    assert!(stdout.contains("version"));
}

#[test]
fn output_alias_and_double_dash_disambiguation() {
    let directory = TempDir::new().unwrap();
    let source = copy_as(directory.path(), "kelivo-json1.zip", "to-kelivo");
    let captured = lcb_binary(
        &[
            "--",
            "to-kelivo",
            "--to",
            "rikkahub",
            "--output",
            "out.zip",
        ],
        Some(directory.path()),
    );
    assert_eq!(captured.code, 0, "stderr: {}", captured.stderr);
    assert!(directory.path().join("out.zip").exists());
    assert_eq!(fs::read(source).unwrap(), fs::read(historical("kelivo-json1.zip")).unwrap());
}

#[test]
fn refuses_to_replace_source_base_or_hardlink_alias_even_with_force() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "kelivo-json1.zip");
    let before = fs::read(&source).unwrap();

    assert_eq!(
        run(&[
            os(&source),
            os("--to"),
            os("rikkahub"),
            os("-o"),
            os(&source),
            os("--force"),
        ]),
        1
    );
    assert_eq!(fs::read(&source).unwrap(), before);

    let alias = directory.path().join("alias.zip");
    fs::hard_link(&source, &alias).unwrap();
    assert_eq!(
        run(&[
            os(&source),
            os("--to"),
            os("rikkahub"),
            os("-o"),
            os(&alias),
            os("--force"),
        ]),
        1
    );
    assert_eq!(fs::read(&source).unwrap(), before);

    let base = copy_as(directory.path(), "kelivo-json1.zip", "base.zip");
    let base_before = fs::read(&base).unwrap();
    assert_eq!(
        run(&[
            os(&source),
            os("--to"),
            os("kelivo"),
            os("--merge-into"),
            os(&base),
            os("-o"),
            os(&base),
            os("--force"),
        ]),
        1
    );
    assert_eq!(fs::read(&base).unwrap(), base_before);
}

#[test]
fn interactive_preview_cancel_eof_and_separate_confirmations() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "kelivo-json1.zip");
    let output = directory.path().join("interactive.zip");

    let (code, stdout, stderr) = run_interactive(
        &[os(&source), os("--to"), os("kelivo"), os("-o"), os(&output)],
        b"n\n",
    );
    assert_eq!(code, 130);
    assert!(!output.exists());
    assert!(stdout.contains("检测结果"));
    assert!(stdout.contains("转换预览"));
    assert!(stderr.contains("已取消"));

    let (code, _, _) = run_interactive(
        &[os(&source), os("--to"), os("kelivo"), os("-o"), os(&output)],
        b"",
    );
    assert_eq!(code, 130);
    assert!(!output.exists());

    let (code, stdout, _) = run_interactive(
        &[os(&source), os("--to"), os("kelivo"), os("-o"), os(&output)],
        b"y\n",
    );
    assert_eq!(code, 0);
    assert!(output.exists());
    assert!(stdout.contains("转换完成"));

    let existing = directory.path().join("existing.zip");
    fs::write(&existing, b"original").unwrap();
    let (code, _, _) = run_interactive(
        &[os(&source), os("--to"), os("kelivo"), os("-o"), os(&existing)],
        b"n\n",
    );
    assert_eq!(code, 130);
    assert_eq!(fs::read(&existing).unwrap(), b"original");

    let (code, _, _) = run_interactive(
        &[os(&source), os("--to"), os("kelivo"), os("-o"), os(&existing)],
        b"y\nn\n",
    );
    assert_eq!(code, 130);
    assert_eq!(fs::read(&existing).unwrap(), b"original");

    let (code, _, _) = run_interactive(
        &[os(&source), os("--to"), os("kelivo"), os("-o"), os(&existing)],
        b"y\ny\n",
    );
    assert_eq!(code, 0);
    assert_ne!(fs::read(&existing).unwrap(), b"original");
}

#[test]
fn interactive_target_selection_when_to_is_absent() {
    let directory = TempDir::new().unwrap();
    let source = copy_fixture(directory.path(), "kelivo-json1.zip");
    let output = directory.path().join("selected.zip");
    let (code, stdout, stderr) = run_interactive(
        &[os(&source), os("-o"), os(&output)],
        b"1\ny\n",
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(output.exists());
    assert!(stdout.contains("检测结果"));
    assert!(stdout.contains("目标应用"));
}

#[test]
fn wizard_rejects_zero_then_uses_the_selected_target() {
    let dir = TempDir::new().unwrap();
    let source = copy_fixture(dir.path(), "kelivo-json1.zip");
    let (code, _, _) = run_interactive(&[os(&source)], b"0\n2\ny\n");
    assert_eq!(code, 0);
    assert!(dir.path().join("kelivo-json1.kelivo.zip").is_file());
    assert!(!dir.path().join("kelivo-json1.rikkahub.zip").exists());
}
