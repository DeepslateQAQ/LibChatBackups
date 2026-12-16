//! `lcb` and `rikkelivo` command line entry points.
//!
//! The public surface is intentionally small: one `run` function that accepts
//! `argv` including the program name and returns the process exit code. Both
//! binaries and the Python binding go through the same implementation.

mod args;
mod terminal;
mod ui;

use args::{Action, Options};
use lcb_codecs::{
    detect, formats, parse, prepare, write, Error, Input, Output, ParseOptions, WriteOptions,
    WriteResult,
};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// Shared terminal state for the non-interactive and wizard paths.
pub(crate) struct Ui<'a> {
    pub input: &'a mut dyn BufRead,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub interactive: bool,
    terminal_input: bool,
}

#[derive(Debug)]
pub(crate) enum Failure {
    Usage(String),
    Conversion(Error),
    Cancelled,
}

impl Failure {
    fn code(&self) -> i32 {
        match self {
            Self::Usage(_) => 2,
            Self::Conversion(_) => 1,
            Self::Cancelled => 130,
        }
    }

    fn report(&self, ui: &mut Ui<'_>, program: &str) {
        match self {
            Self::Usage(message) => {
                let _ = writeln!(ui.err, "error: {message}");
                let _ = writeln!(
                    ui.err,
                    "用法: {program} SOURCE --to <FORMAT> [OPTIONS]（--help 查看完整用法）"
                );
            }
            Self::Conversion(error) => {
                let _ = writeln!(
                    ui.err,
                    "error: {}: {}（无法完成转换）",
                    error.code, error.message
                );
                ui::report_losses(ui.err, &error.diagnostics, "损失明细：");
                ui::report_info(ui.err, &error.diagnostics);
            }
            Self::Cancelled => {
                let _ = writeln!(ui.err, "已取消，未发布任何输出");
            }
        }
        let _ = ui.err.flush();
    }
}

fn usage(message: impl Into<String>) -> Failure {
    Failure::Usage(message.into())
}

/// Run the command line. `args` includes `argv[0]`.
pub fn run(args: impl IntoIterator<Item = OsString>) -> i32 {
    let interactive = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && terminal_is_sensible();
    #[cfg(unix)]
    let signal = if interactive {
        Some(SignalGuard::install())
    } else {
        None
    };
    let code = {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let stderr = std::io::stderr();
        let mut input = stdin.lock();
        let mut out = stdout.lock();
        let mut err = stderr.lock();
        run_ui(args, Ui {
            input: &mut input,
            out: &mut out,
            err: &mut err,
            interactive,
            terminal_input: true,
        })
    };
    #[cfg(unix)]
    drop(signal);
    code
}

/// Ctrl-C during the interactive wizard exits with code 130 instead of
/// surfacing as a raw signal death. The previous handler is restored when the
/// call returns normally so an embedding process keeps its own behaviour.
#[cfg(unix)]
struct SignalGuard(Option<libc::sighandler_t>);

#[cfg(unix)]
impl SignalGuard {
    fn install() -> Self {
        unsafe extern "C" fn interrupt(_: libc::c_int) {
            terminal::restore_echo();
            unsafe { libc::_exit(130) };
        }
        let handler = interrupt as *const () as libc::sighandler_t;
        let previous = unsafe { libc::signal(libc::SIGINT, handler) };
        Self(if previous == libc::SIG_ERR {
            None
        } else {
            Some(previous)
        })
    }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.0 {
            unsafe {
                libc::signal(libc::SIGINT, previous);
            }
        }
    }
}

/// Run with caller-supplied streams. Exposed only so the CLI contract can be
/// exercised without a real terminal; the Python binding uses [`run`].
#[doc(hidden)]
pub fn run_with(
    args: impl IntoIterator<Item = OsString>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
    interactive: bool,
) -> i32 {
    run_ui(args, Ui { input, out, err, interactive, terminal_input: false })
}

fn run_ui(args: impl IntoIterator<Item = OsString>, mut ui: Ui<'_>) -> i32 {
    let args: Vec<OsString> = args.into_iter().collect();
    let program = args::program_name(args.first());
    let command = match args::parse(args) {
        Ok(command) => command,
        Err(message) => {
            Failure::Usage(message).report(&mut ui, &program);
            return 2;
        }
    };
    match command.action {
        Action::Help => {
            let _ = write!(ui.out, "{}", args::help(&command.program));
            let _ = ui.out.flush();
            0
        }
        Action::Version => {
            let _ = writeln!(
                ui.out,
                "{}, version {}",
                command.program,
                env!("CARGO_PKG_VERSION")
            );
            let _ = ui.out.flush();
            0
        }
        Action::Convert => {
            if let Some(deprecated) = &command.deprecated {
                let _ = writeln!(
                    ui.err,
                    "{} 已弃用；请改用 `lcb SOURCE --to {}`（`rikkelivo SOURCE --to {}` 同样有效）",
                    deprecated.command, deprecated.target, deprecated.target
                );
                let _ = ui.err.flush();
            }
            match execute(&mut ui, &command.options) {
                Ok(()) => 0,
                Err(failure) => {
                    failure.report(&mut ui, &command.program);
                    failure.code()
                }
            }
        }
    }
}

fn terminal_is_sensible() -> bool {
    std::env::var_os("TERM")
        .map(|value| !value.to_string_lossy().eq_ignore_ascii_case("dumb"))
        .unwrap_or(true)
}

struct Target {
    encryption: Vec<String>,
}

fn target_capabilities(id: &str, legacy_requested: bool) -> Result<Target, Failure> {
    let format = formats()
        .into_iter()
        .find(|format| format.id == id)
        .ok_or_else(|| usage(format!("未知目标格式: {id}")))?;
    if !format.capabilities.write {
        return Err(usage(format!("目标格式 {id} 只读，无法写出")));
    }
    if legacy_requested && !format.capabilities.legacy {
        return Err(usage(format!(
            "目标格式 {id} 没有 legacy 输出；--legacy 仅适用于 rikkahub、kelivo、cuplivo"
        )));
    }
    Ok(Target {
        encryption: format.capabilities.encryption,
    })
}

fn validate_source_format(id: &str) -> Result<(), Failure> {
    if formats().iter().any(|format| format.id == id) {
        Ok(())
    } else {
        Err(usage(format!("未知来源格式: {id}")))
    }
}

fn read_password(path: Option<&Path>) -> Result<Option<Zeroizing<String>>, Failure> {
    let Some(path) = path else {
        return Ok(None);
    };
    let bytes = fs::read(path)
        .map_err(|_| usage(format!("无法读取口令文件: {}", path.display())))?;
    let mut text = String::from_utf8(bytes)
        .map_err(|_| usage(format!("口令文件不是 UTF-8: {}", path.display())))?;
    // Exactly one line ending is part of the file convention, not the secret.
    if text.ends_with("\r\n") {
        text.truncate(text.len() - 2);
    } else if text.ends_with('\n') {
        text.truncate(text.len() - 1);
    }
    if text.is_empty() {
        return Err(usage(format!("口令文件为空: {}", path.display())));
    }
    Ok(Some(Zeroizing::new(text)))
}

fn execute(ui: &mut Ui<'_>, options: &Options) -> Result<(), Failure> {
    let metadata = fs::metadata(&options.source).map_err(|_| {
        usage(format!(
            "源文件不存在或不可访问: {}",
            options.source.display()
        ))
    })?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(usage(format!(
            "源路径必须是文件或目录: {}",
            options.source.display()
        )));
    }

    if let Some(from) = &options.from {
        validate_source_format(from)?;
    }

    let mut password = read_password(options.password_file.as_deref())?;
    let mut base_password = read_password(options.base_password_file.as_deref())?;
    let mut output_password = read_password(options.output_password_file.as_deref())?;

    if options.allow_plaintext && (output_password.is_some() || options.encryption.is_some()) {
        return Err(usage(
            "--allow-plaintext 与 --output-password-file、--encryption 互斥",
        ));
    }
    if options.encryption.is_some() && output_password.is_none() && !ui.interactive {
        return Err(usage("--encryption 需要同时提供 --output-password-file"));
    }

    let explicit_target = match &options.to {
        Some(id) => Some((id.clone(), target_capabilities(id, options.legacy)?)),
        None if ui.interactive => None,
        None => {
            return Err(usage(format!(
                "缺少 --to（目标格式）；可写目标为 {}",
                args::WRITABLE.join(", ")
            )))
        }
    };

    let input = Input::Path(options.source.clone());
    let detections = detect(&input).map_err(Failure::Conversion)?;
    let source_encrypted = detections.iter().any(|hit| hit.requires_password);
    if ui.interactive {
        ui::show_detection(ui, &detections, source_encrypted);
    }
    if source_encrypted && password.is_none() {
        if !ui.interactive {
            return Err(usage("源备份已加密，需要 --password-file"));
        }
        password = Some(ui::password(ui, "源备份口令")?);
    }

    let (target_id, target) = match explicit_target {
        Some(target) => target,
        None => {
            let id = ui::choose_target(ui, &detections, options.legacy)?;
            let capabilities = target_capabilities(&id, options.legacy)?;
            (id, capabilities)
        }
    };
    let mut input_encrypted = source_encrypted;
    let base_doc = if let Some(base_path) = &options.merge_into {
        let metadata = fs::metadata(base_path).map_err(|_| {
            usage(format!("--merge-into 底包不存在: {}", base_path.display()))
        })?;
        if !metadata.is_file() {
            return Err(usage(format!(
                "--merge-into 必须是备份文件: {}",
                base_path.display()
            )));
        }
        let base_input = Input::Path(base_path.clone());
        let base_detections = detect(&base_input).map_err(base_failure)?;
        let base_encrypted = base_detections.iter().any(|hit| hit.requires_password);
        input_encrypted |= base_encrypted;
        if !base_detections.iter().any(|hit| hit.id == target_id) {
            return Err(usage(format!(
                "--merge-into 底包不属于目标格式 {target_id}"
            )));
        }
        if base_encrypted && base_password.is_none() {
            if !ui.interactive {
                return Err(usage("--merge-into 底包已加密，需要 --base-password-file"));
            }
            base_password = Some(ui::password(ui, "底包口令")?);
        }
        let base_options = ParseOptions {
            format: Some(target_id.clone()),
            password: base_password.as_ref().map(|value| value.to_string()),
        };
        let document = parse(&base_input, &base_options).map_err(base_failure)?;
        if document.format != target_id {
            return Err(usage(format!(
                "--merge-into 底包格式为 {}，与目标 {target_id} 不一致",
                document.format
            )));
        }
        Some(document)
    } else {
        None
    };

    let encrypt = output_password.is_some() || options.encryption.is_some()
        || (input_encrypted && !options.allow_plaintext);
    if input_encrypted && !options.allow_plaintext && output_password.is_none()
        && options.encryption.is_none() && (!ui.interactive || target.encryption.is_empty())
    {
        return Err(usage(
            "源或底包为加密备份；需要 --output-password-file 重新加密，或使用 --allow-plaintext 显式输出明文",
        ));
    }

    let algorithm = encrypt.then(|| options.encryption.clone().unwrap_or_else(|| "aes256gcm".into()));
    if let Some(algorithm) = &algorithm {
        if !target.encryption.contains(algorithm) {
            return Err(usage(format!(
                "目标格式 {target_id} 不支持加密算法 {algorithm}"
            )));
        }
    }

    let output = match &options.output {
        Some(path) => path.clone(),
        None => default_output(&options.source, metadata.is_dir(), &target_id, options.legacy, encrypt)?,
    };
    validate_output(&output)?;
    let existed = fs::symlink_metadata(&output).is_ok();
    if existed && !options.force && !ui.interactive {
        return Err(usage(format!(
            "{} 已存在（使用 --force 覆盖）",
            output.display()
        )));
    }

    let parse_options = ParseOptions {
        format: options.from.clone(),
        password: password.as_ref().map(|value| value.to_string()),
    };
    let mut document = parse(&input, &parse_options).map_err(Failure::Conversion)?;
    // Password files are inputs too. Reserve them and their aliases using the
    // same publication checks as the source and the merge base, even with -f.
    document.sources.extend([
        &options.password_file,
        &options.base_password_file,
        &options.output_password_file,
    ].into_iter().flatten().cloned());
    if encrypt && output_password.is_none() {
        let secret = ui::password(ui, "输出口令")?;
        if secret != ui::password(ui, "再次输入输出口令")? {
            return Err(usage("两次输出口令不一致"));
        }
        output_password = Some(secret);
    }

    let write_options = WriteOptions {
        format: target_id.clone(),
        legacy: options.legacy,
        strict: options.strict,
        exclude_credentials: options.exclude_credentials,
        allow_plaintext: options.allow_plaintext,
        password: output_password.as_ref().map(|value| value.to_string()),
        encryption: algorithm.clone(),
    };
    let plan = prepare(&document, base_doc.as_ref(), &write_options).map_err(prepare_failure)?;

    let mut force = options.force;
    if ui.interactive {
        ui::show_preview(ui, &plan, &target_id, options.legacy, &output);
        if existed && !force {
            if !ui::confirm(
                ui,
                &format!("{} 已存在，覆盖？", output.display()),
                false,
            )? {
                return Err(Failure::Cancelled);
            }
            force = true;
        }
        if !ui::confirm(ui, "开始转换并发布？", false)? {
            return Err(Failure::Cancelled);
        }
    }

    let result: WriteResult = write(
        &plan,
        Output::Path {
            path: output.clone(),
            force,
        },
    )
    .map_err(Failure::Conversion)?;

    ui::print_summary(ui, &result, &target_id, options.legacy, &output);
    ui::report_losses(
        ui.err,
        &result.diagnostics,
        "损失提示（以下内容会被降级、丢弃或无法等价值恢复）：",
    );
    ui::report_info(ui.err, &result.diagnostics);
    ui::print_encryption(ui.err, algorithm.as_deref(), input_encrypted);
    let published = result.path.as_deref().unwrap_or(&output);
    ui::print_overwrite(ui.err, existed, published);
    Ok(())
}

fn base_failure(error: Error) -> Failure {
    match error.code.as_str() {
        "format.unknown" | "format.ambiguous" | "format.mismatch" | "password.required" => {
            Failure::Usage(format!(
                "--merge-into 底包无法按目标格式读取: {}: {}",
                error.code, error.message
            ))
        }
        _ => Failure::Conversion(error),
    }
}

fn prepare_failure(error: Error) -> Failure {
    match error.code.as_str() {
        "format.read_only"
        | "format.unknown"
        | "format.unsupported_version"
        | "password.required"
        | "options.invalid"
        | "encryption.unsupported"
        | "encryption.plaintext_forbidden"
        | "merge.format_mismatch" => Failure::Usage(format!("{}: {}", error.code, error.message)),
        _ => Failure::Conversion(error),
    }
}

fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn validate_output(path: &Path) -> Result<(), Failure> {
    let parent = parent_dir(path);
    match fs::metadata(&parent) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(usage(format!("输出目录不是目录: {}", parent.display()))),
        Err(_) => {
            return Err(usage(format!(
                "输出目录不存在: {}",
                parent.display()
            )))
        }
    }
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            return Err(usage(format!("输出路径是一个目录: {}", path.display())))
        }
        _ => Ok(()),
    }
}

fn default_output(
    source: &Path,
    directory: bool,
    target: &str,
    legacy: bool,
    encrypted: bool,
) -> Result<PathBuf, Failure> {
    let stem = if directory {
        source.file_name()
    } else {
        source.file_stem()
    }
    .ok_or_else(|| usage("无法从源路径推导默认输出名；请使用 -o 指定"))?;
    let mut name = stem.to_os_string();
    name.push(".");
    name.push(target);
    if legacy {
        name.push(".legacy");
    }
    name.push(if encrypted { ".kbackup" } else { ".zip" });
    let parent = source.parent().unwrap_or_else(|| Path::new(""));
    Ok(if parent.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        parent.join(name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newline_stripping_keeps_the_secret_inside_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("password");
        fs::write(&path, b"secret\n").unwrap();
        assert_eq!(
            read_password(Some(&path)).unwrap().unwrap().as_str(),
            "secret"
        );
        fs::write(&path, b"secret\n\n").unwrap();
        assert_eq!(
            read_password(Some(&path)).unwrap().unwrap().as_str(),
            "secret\n"
        );
        fs::write(&path, b"secret").unwrap();
        assert_eq!(
            read_password(Some(&path)).unwrap().unwrap().as_str(),
            "secret"
        );
    }
}
