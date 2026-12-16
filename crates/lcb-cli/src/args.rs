//! Argument grammar for the `lcb` and legacy `rikkelivo` entry points.
//!
//! Parsing is deliberately dependency-free: the grammar is small and the
//! documentation promises exact exit codes, `--` disambiguation and hidden
//! legacy subcommands.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub const WRITABLE: [&str; 4] = ["rikkahub", "kelivo", "cuplivo", "cherry-studio"];
const ENCRYPTIONS: [&str; 2] = ["aes256gcm", "chacha20poly1305"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Help,
    Version,
    Convert,
}

#[derive(Debug, Clone)]
pub struct Deprecated {
    pub command: &'static str,
    pub target: &'static str,
}

#[derive(Debug, Default)]
pub struct Options {
    pub source: PathBuf,
    pub to: Option<String>,
    pub output: Option<PathBuf>,
    pub force: bool,
    pub legacy: bool,
    pub from: Option<String>,
    pub merge_into: Option<PathBuf>,
    pub strict: bool,
    pub exclude_credentials: bool,
    pub allow_plaintext: bool,
    pub encryption: Option<String>,
    pub password_file: Option<PathBuf>,
    pub base_password_file: Option<PathBuf>,
    pub output_password_file: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Command {
    pub program: String,
    pub action: Action,
    pub options: Options,
    pub deprecated: Option<Deprecated>,
}

/// Parse `args`, whose first element is the program name.
pub fn parse(mut args: Vec<OsString>) -> Result<Command, String> {
    let program = program_name(args.first());
    if !args.is_empty() {
        args.remove(0);
    }
    if flag_present(&args, &["-h", "--help"]) {
        return Ok(Command {
            program,
            action: Action::Help,
            options: Options::default(),
            deprecated: None,
        });
    }
    if flag_present(&args, &["-V", "--version"]) {
        return Ok(Command {
            program,
            action: Action::Version,
            options: Options::default(),
            deprecated: None,
        });
    }

    let mut deprecated = None;
    let mut rest: &[OsString] = &args;
    if let Some(first) = args.first().and_then(|value| value.to_str()) {
        let target = match first {
            "to-rikkahub" => Some(("to-rikkahub", "rikkahub")),
            "to-kelivo" => Some(("to-kelivo", "kelivo")),
            _ => None,
        };
        if let Some((command, target)) = target {
            deprecated = Some(Deprecated { command, target });
            rest = &args[1..];
        }
    }

    let mut options = Options::default();
    let mut positional: Vec<OsString> = Vec::new();
    let mut index = 0;
    while index < rest.len() {
        let token = &rest[index];
        if let Some(value) = token.to_str() {
            if value == "--" {
                let escaped = rest.get(index + 1).ok_or_else(|| {
                    "`--` 后需要一个路径".to_string()
                })?;
                positional.push(escaped.clone());
                index += 2;
                continue;
            }
            if let Some((name, attached)) = value.split_once('=') {
                if name.starts_with("--") {
                    if attached.is_empty() && takes_value(name) {
                        return Err(format!("选项 {name} 需要一个值"));
                    }
                    match name {
                        "--to" => options.to = Some(attached.to_string()),
                        "--from" => options.from = Some(attached.to_string()),
                        "--output" => options.output = Some(PathBuf::from(attached)),
                        "--merge-into" => options.merge_into = Some(PathBuf::from(attached)),
                        "--encryption" => options.encryption = Some(attached.to_string()),
                        "--password-file" => options.password_file = Some(PathBuf::from(attached)),
                        "--base-password-file" => {
                            options.base_password_file = Some(PathBuf::from(attached))
                        }
                        "--output-password-file" => {
                            options.output_password_file = Some(PathBuf::from(attached))
                        }
                        "--force" | "--legacy" | "--strict" | "--exclude-credentials"
                        | "--allow-plaintext" => {
                            return Err(format!("选项 {name} 不接受值"))
                        }
                        _ => return Err(format!("未知选项: {name}")),
                    }
                    index += 1;
                    continue;
                }
            }
            match value {
                "-f" | "--force" => options.force = true,
                "--legacy" => options.legacy = true,
                "--strict" => options.strict = true,
                "--exclude-credentials" => options.exclude_credentials = true,
                "--allow-plaintext" => options.allow_plaintext = true,
                "-o" | "--output" => {
                    options.output = Some(PathBuf::from(next_value(rest, &mut index, value)?));
                }
                "--to" => options.to = Some(next_utf8(rest, &mut index, value)?),
                "--from" => options.from = Some(next_utf8(rest, &mut index, value)?),
                "--merge-into" => {
                    options.merge_into = Some(PathBuf::from(next_value(rest, &mut index, value)?))
                }
                "--encryption" => options.encryption = Some(next_utf8(rest, &mut index, value)?),
                "--password-file" => {
                    options.password_file = Some(PathBuf::from(next_value(rest, &mut index, value)?))
                }
                "--base-password-file" => {
                    options.base_password_file =
                        Some(PathBuf::from(next_value(rest, &mut index, value)?))
                }
                "--output-password-file" => {
                    options.output_password_file =
                        Some(PathBuf::from(next_value(rest, &mut index, value)?))
                }
                _ if value.starts_with("-o") && value.len() > 2 => {
                    options.output = Some(PathBuf::from(&value[2..]));
                }
                _ if value.starts_with('-') && value != "-" => {
                    return Err(format!("未知选项: {value}"));
                }
                _ => positional.push(token.clone()),
            }
        } else {
            positional.push(token.clone());
        }
        index += 1;
    }

    if let Some(deprecated) = &deprecated {
        if options.to.is_some() {
            return Err(format!(
                "旧命令 {} 不接受 --to；它固定输出 {}",
                deprecated.command, deprecated.target
            ));
        }
        options.to = Some(deprecated.target.to_string());
        match positional.len() {
            0 => return Err("缺少 SOURCE".to_string()),
            1 => options.source = PathBuf::from(&positional[0]),
            2 => {
                if options.output.is_some() {
                    return Err("输出路径同时由位置参数和 -o 指定".to_string());
                }
                options.source = PathBuf::from(&positional[0]);
                options.output = Some(PathBuf::from(&positional[1]));
            }
            _ => return Err("旧命令最多接受 SOURCE 与 OUTPUT 两个位置参数".to_string()),
        }
    } else {
        match positional.len() {
            0 => return Err("缺少 SOURCE".to_string()),
            1 => options.source = PathBuf::from(&positional[0]),
            _ => return Err("只接受一个 SOURCE 路径".to_string()),
        }
    }

    if options.source.as_os_str().is_empty() {
        return Err("缺少 SOURCE".to_string());
    }
    if let Some(to) = &mut options.to {
        *to = to.to_ascii_lowercase();
    }
    if let Some(from) = &mut options.from {
        *from = from.to_ascii_lowercase();
    }
    if let Some(encryption) = &mut options.encryption {
        *encryption = encryption.to_ascii_lowercase();
    }
    if let Some(to) = &options.to {
        if !WRITABLE.contains(&to.as_str()) {
            return Err(format!(
                "目标格式 {to} 不可写；--to 仅接受 {}",
                WRITABLE.join(", ")
            ));
        }
    }
    if let Some(from) = &options.from {
        if from.trim().is_empty() {
            return Err("--from 需要一个格式名".to_string());
        }
    }
    if let Some(encryption) = &options.encryption {
        if !ENCRYPTIONS.contains(&encryption.as_str()) {
            return Err(format!(
                "未知加密算法 {encryption}；仅支持 {}",
                ENCRYPTIONS.join(", ")
            ));
        }
    }
    if options.base_password_file.is_some() && options.merge_into.is_none() {
        return Err("--base-password-file 需要同时提供 --merge-into".to_string());
    }

    Ok(Command {
        program,
        action: Action::Convert,
        options,
        deprecated,
    })
}

pub fn program_name(value: Option<&OsString>) -> String {
    value
        .and_then(|value| Path::new(value).file_name())
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| "lcb".to_string())
}

fn next_value(args: &[OsString], index: &mut usize, option: &str) -> Result<OsString, String> {
    *index += 1;
    args.get(*index)
        // Never consume an encryption or strictness flag as a destination.
        // Leading dashes in paths can be passed with --output=... or ./... .
        .filter(|value| !value.is_empty() && (*value == "-" || !value.as_encoded_bytes().starts_with(b"-")))
        .cloned()
        .ok_or_else(|| format!("选项 {option} 需要一个值"))
}

fn next_utf8(args: &[OsString], index: &mut usize, option: &str) -> Result<String, String> {
    let value = next_value(args, index, option)?;
    value
        .into_string()
        .map_err(|_| format!("选项 {option} 的值必须是 UTF-8"))
}

fn takes_value(option: &str) -> bool {
    matches!(
        option,
        "-o"
            | "--output"
            | "--to"
            | "--from"
            | "--merge-into"
            | "--encryption"
            | "--password-file"
            | "--base-password-file"
            | "--output-password-file"
    )
}

/// Find a help/version flag without treating an option value or a token
/// escaped by `--` as a flag. This mirrors the parser's precedence so help
/// never validates the source.
fn flag_present(args: &[OsString], wanted: &[&str]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let Some(value) = args[index].to_str() else {
            index += 1;
            continue;
        };
        if value == "--" {
            index += 2;
            continue;
        }
        if takes_value(value) {
            index += 2;
            continue;
        }
        if wanted.contains(&value) {
            return true;
        }
        index += 1;
    }
    false
}

pub fn help(program: &str) -> String {
    format!(
        "\
{program} {version}
Convert chat backups between applications.

Usage: {program} SOURCE [OPTIONS]
       {program} SOURCE --to <FORMAT> [OPTIONS]

参数:
  SOURCE                         要读取的备份文件或目录

选项:
      --to <FORMAT>              可写目标: {writable}
      --from <FORMAT>            强制指定来源格式
  -o, --output <PATH>            输出路径（默认 <stem>.<format>[.legacy].zip）
  -f, --force                    替换已存在的输出文件
      --legacy                   写出目标的历史格式（仅前三个客户端）
      --merge-into <BASE>        读取已有目标格式备份并作为合并底包
      --strict                   存在任何损失时拒绝写出
      --exclude-credentials      清除已保存的认证凭据
      --allow-plaintext          加密源未提供输出口令时显式写出明文
      --encryption <ALG>         aes256gcm 或 chacha20poly1305
      --password-file <PATH>     从 UTF-8 文件读取源口令
      --base-password-file <PATH> 从 UTF-8 文件读取 --merge-into 的口令
      --output-password-file <PATH> 从 UTF-8 文件读取输出口令
  -h, --help                     显示帮助
      --version                  显示版本

口令文件末尾会去掉一个换行符。交互模式下可隐藏输入口令。加密输出默认使用 .kbackup。
退出码: 0 成功, 1 转换失败或严格损失, 2 参数错误, 130 取消。
",
        version = env!("CARGO_PKG_VERSION"),
        writable = WRITABLE.join(", ")
    )
}
