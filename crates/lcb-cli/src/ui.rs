//! Terminal presentation shared by the non-interactive and wizard paths.
//! Every prompt defaults to No and an EOF cancels without publishing.

use crate::{Failure, Ui};
use lcb_codecs::{Detection, Diagnostic, Plan, Severity, WriteResult};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use zeroize::Zeroizing;

pub(crate) fn show_detection(ui: &mut Ui<'_>, detections: &[Detection], encrypted: bool) {
    let ids: Vec<&str> = detections.iter().map(|hit| hit.id.as_str()).collect();
    let container = detections
        .iter()
        .map(|hit| hit.container.as_str())
        .find(|value| !value.is_empty());
    let _ = writeln!(ui.out, "检测结果");
    let _ = writeln!(
        ui.out,
        "  来源: {}{}",
        ids.join(" / "),
        container
            .map(|value| format!("（{value}）"))
            .unwrap_or_default()
    );
    let format_version = detections.iter().find_map(|hit| hit.format_version);
    let schema_version = detections.iter().find_map(|hit| hit.schema_version);
    if format_version.is_some() || schema_version.is_some() {
        let _ = writeln!(
            ui.out,
            "  版本: 格式 {}, schema {}",
            format_version
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into()),
            schema_version
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        );
    }
    let _ = writeln!(
        ui.out,
        "  加密: {}",
        if encrypted {
            "是"
        } else {
            "否"
        }
    );
    let _ = ui.out.flush();
}

pub(crate) fn choose_target(
    ui: &mut Ui<'_>,
    detections: &[Detection],
    legacy: bool,
) -> Result<String, Failure> {
    let writable = crate::args::WRITABLE;
    let detected = detections
        .iter()
        .find(|hit| writable.contains(&hit.id.as_str()))
        .map(|hit| hit.id.as_str())
        .unwrap_or("kelivo");
    loop {
        let _ = writeln!(ui.out, "\n目标应用:");
        for (index, id) in writable.iter().enumerate() {
            let legacy_note = if *id == "cherry-studio" {
                "（无 legacy 输出）"
            } else if legacy {
                "（--legacy）"
            } else {
                ""
            };
            let _ = writeln!(ui.out, "  {}. {id}{legacy_note}", index + 1);
        }
        let _ = write!(ui.out, "选择 [1-4]（默认 {detected}）: ");
        let _ = ui.out.flush();
        let answer = read_line(ui)?;
        let answer = answer.trim().to_ascii_lowercase();
        let selected = if answer.is_empty() {
            Some(detected)
        } else if let Ok(number) = answer.parse::<usize>() {
            number.checked_sub(1).and_then(|index| writable.get(index)).copied()
        } else {
            writable.iter().copied().find(|id| *id == answer)
        };
        match selected {
            Some("cherry-studio") if legacy => {
                let _ = writeln!(ui.out, "cherry-studio 没有 legacy 输出，请选择其他目标。");
            }
            Some(id) => return Ok(id.to_string()),
            None => {
                let _ = writeln!(ui.out, "请输入 1-4 或目标格式名。");
            }
        }
    }
}

pub(crate) fn show_preview(
    ui: &mut Ui<'_>,
    plan: &Plan,
    target: &str,
    legacy: bool,
    output: &Path,
) {
    let _ = writeln!(ui.out, "\n转换预览");
    print_counts(ui.out, &plan.counts);
    let _ = writeln!(
        ui.out,
        "  格式: {target}{}",
        if legacy { "（legacy）" } else { "" }
    );
    let _ = writeln!(ui.out, "  输出: {}", output.display());
    let _ = ui.out.flush();
    report_losses(
        ui.err,
        &plan.diagnostics,
        "以下内容会被降级、丢弃或无法等价值恢复：",
    );
    report_info(ui.err, &plan.diagnostics);
}

pub(crate) fn confirm(
    ui: &mut Ui<'_>,
    question: &str,
    default: bool,
) -> Result<bool, Failure> {
    loop {
        let hint = if default { "[Y/n]" } else { "[y/N]" };
        let _ = write!(ui.out, "{question} {hint} ");
        let _ = ui.out.flush();
        let answer = read_line(ui)?.trim().to_ascii_lowercase();
        match answer.as_str() {
            "" => return Ok(default),
            "y" | "yes" | "是" => return Ok(true),
            "n" | "no" | "否" => return Ok(false),
            _ => {
                let _ = writeln!(ui.out, "请输入 y 或 n。");
            }
        }
    }
}

pub(crate) fn password(ui: &mut Ui<'_>, prompt: &str) -> Result<Zeroizing<String>, Failure> {
    // Disable echo before printing the prompt so a fast reply stays hidden.
    let hidden = ui.terminal_input.then(crate::terminal::HiddenInput::begin).transpose()?;
    let _ = write!(ui.out, "{prompt}（隐藏输入）: ");
    let _ = ui.out.flush();
    let line = read_line(ui);
    drop(hidden);
    let _ = writeln!(ui.out);
    let _ = ui.out.flush();
    let secret = Zeroizing::new(line?);
    if secret.is_empty() {
        return Err(Failure::Cancelled);
    }
    Ok(secret)
}

fn read_line(ui: &mut Ui<'_>) -> Result<String, Failure> {
    let mut line = String::new();
    match ui.input.read_line(&mut line) {
        Ok(0) => Err(Failure::Cancelled),
        Ok(_) => {
            if let Some(stripped) = line.strip_suffix('\n') {
                line.truncate(stripped.len());
            }
            if let Some(stripped) = line.strip_suffix('\r') {
                line.truncate(stripped.len());
            }
            Ok(line)
        }
        Err(_) => Err(Failure::Cancelled),
    }
}

pub(crate) fn print_summary(
    ui: &mut Ui<'_>,
    result: &WriteResult,
    target: &str,
    legacy: bool,
    fallback: &Path,
) {
    let _ = writeln!(ui.out, "转换完成");
    print_counts(ui.out, &result.counts);
    let _ = writeln!(
        ui.out,
        "  格式: {target}{}",
        if legacy { "（legacy）" } else { "" }
    );
    let _ = writeln!(
        ui.out,
        "  输出: {}",
        result
            .path
            .as_deref()
            .unwrap_or(fallback)
            .display()
    );
    let _ = ui.out.flush();
}

fn print_counts(out: &mut dyn Write, counts: &BTreeMap<String, usize>) {
    let mut printed = false;
    for (kind, count) in counts {
        if *count == 0 {
            continue;
        }
        printed = true;
        let _ = writeln!(out, "  {}: {count}", label(kind));
    }
    if !printed {
        let _ = writeln!(out, "  数据: 仅设置");
    }
}

fn label(kind: &str) -> &str {
    match kind {
        "conversation" => "会话",
        "message" => "消息",
        "revision_group" => "修订组",
        "memory" => "记忆",
        "workspace" => "工作区",
        "assistant" => "助手",
        "provider" => "提供商",
        "model" => "模型",
        "project" => "项目",
        "knowledge_base" => "知识库",
        "document" => "文档",
        "artifact" => "作品",
        "task" => "任务",
        "preference" => "设置",
        "asset" => "文件",
        "usage" => "用量记录",
        other => other,
    }
}

/// Losses are listed once per category total and once per distinct detail so
/// both the scale and the affected business type are visible.
pub(crate) fn report_losses(err: &mut dyn Write, diagnostics: &[Diagnostic], heading: &str) {
    let losses: Vec<&Diagnostic> = diagnostics
        .iter()
        .filter(|item| item.severity == Severity::Loss && item.count != 0)
        .collect();
    if losses.is_empty() {
        return;
    }
    let _ = writeln!(err, "{heading}");
    let mut totals: BTreeMap<&str, usize> = BTreeMap::new();
    for item in &losses {
        *totals.entry(item.category.as_str()).or_default() += item.count;
    }
    for (category, total) in totals {
        let _ = writeln!(err, "  损失[{category}] 共 {total} 项");
    }
    for item in losses {
        let _ = writeln!(err, "  {}（{}：{}）", item.detail, item.category, item.count);
    }
}

pub(crate) fn report_info(err: &mut dyn Write, diagnostics: &[Diagnostic]) {
    for item in diagnostics {
        if item.severity == Severity::Info && item.count != 0 {
            let _ = writeln!(err, "  提示[{}] {}（{} 项）", item.code, item.detail, item.count);
        }
    }
}

pub(crate) fn print_encryption(
    err: &mut dyn Write,
    algorithm: Option<&str>,
    input_encrypted: bool,
) {
    let state = match algorithm {
        Some(algorithm) => algorithm.to_string(),
        None if input_encrypted => {
            "无（源或底包为加密备份，已按 --allow-plaintext 输出明文）".to_string()
        }
        None => "无".to_string(),
    };
    let _ = writeln!(err, "加密: {state}");
}

pub(crate) fn print_overwrite(err: &mut dyn Write, replaced: bool, path: &Path) {
    let state = if replaced {
        "仅替换已有输出"
    } else {
        "新建输出"
    };
    let _ = writeln!(
        err,
        "覆盖范围: {state} {}（源、底包及别名不受影响）",
        path.display()
    );
}
