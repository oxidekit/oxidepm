//! Human output: tables, the detail view and message lines. JSON output is built here too and
//! never touches the styling.

use oxidepm_core::{AppInfo, AppStatus, ReloadSpec};
use oxidepm_ipc::protocol::AppStatusSnapshot;
use oxidepm_ipc::{DryRunPlan, PolicyDecision};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::style::{self, Role, Theme};
use crate::table::{self, Cell, Column};

/// Global flag for JSON output mode
static JSON_MODE: AtomicBool = AtomicBool::new(false);

/// Enable or disable JSON output mode
pub fn set_json_mode(enabled: bool) {
    JSON_MODE.store(enabled, Ordering::SeqCst);
}

/// `text` with every control character (C0 and C1, ESC and DEL included) replaced by U+FFFD. Any
/// string that did not originate in the CLI (an actor's label, a reason, a note) goes through
/// this before it reaches a terminal: cursor-movement or erase-line sequences in it could
/// otherwise overwrite the lines around it.
pub fn sanitize_terminal(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}

/// Check if JSON output mode is enabled
pub fn is_json_mode() -> bool {
    JSON_MODE.load(Ordering::SeqCst)
}

#[derive(Serialize)]
struct StatusDocument<'a> {
    schema: u32,
    apps: Vec<StatusDocumentRow<'a>>,
}

#[derive(Serialize)]
struct StatusDocumentRow<'a> {
    #[serde(flatten)]
    status: &'a AppStatusSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    lane: Option<StatusLane>,
}

#[derive(Serialize)]
struct StatusLane {}

pub fn print_status_snapshot(apps: &[AppStatusSnapshot], lanes: bool) -> anyhow::Result<()> {
    let document = StatusDocument {
        schema: 1,
        apps: apps
            .iter()
            .map(|status| StatusDocumentRow {
                status,
                lane: lanes.then_some(StatusLane {}),
            })
            .collect(),
    };
    println!("{}", serde_json::to_string_pretty(&document)?);
    Ok(())
}

/// The word for a state, as people read it.
pub fn status_word(status: AppStatus) -> &'static str {
    match status {
        AppStatus::Running => "online",
        AppStatus::Stopped => "stopped",
        AppStatus::Errored => "errored",
        AppStatus::Starting => "starting",
        AppStatus::Stopping => "stopping",
        AppStatus::Building => "building",
        AppStatus::Waiting => "waiting",
        AppStatus::Backoff => "backoff",
        AppStatus::Unhealthy => "unhealthy",
    }
}

/// A state as a badge: its glyph (on terminals that draw glyphs), its word and its look. A
/// stopped app is dim, not red: stopped is not a fault.
pub fn status_badge(theme: &Theme, status: AppStatus) -> Cell {
    let (glyph, role) = match status {
        AppStatus::Running => ("●", Role::Ok),
        AppStatus::Stopped => ("○", Role::Dim),
        AppStatus::Errored => ("✗", Role::BadStrong),
        AppStatus::Starting | AppStatus::Stopping => ("◌", Role::Warn),
        AppStatus::Building | AppStatus::Waiting => ("◌", Role::Accent),
        AppStatus::Backoff => ("↻", Role::Warn),
        AppStatus::Unhealthy => ("▲", Role::Bad),
    };
    let word = status_word(status);
    if theme.glyphs() {
        Cell::styled(format!("{glyph} {word}"), role)
    } else {
        Cell::styled(word, role)
    }
}

/// One line per app that is held or waiting, for under the status table: the table itself has no
/// room for the reason, and a held app otherwise just looks stopped.
pub fn status_notes(theme: &Theme, apps: &[AppStatusSnapshot]) -> Vec<String> {
    let mut notes = Vec::new();
    for app in apps {
        let name = theme.paint(Role::Strong, &sanitize_terminal(&app.name));
        if let Some(reason) = &app.hold_reason {
            let until = app
                .hold_until
                .map(|t| format!(" (until {})", t.format("%Y-%m-%d %H:%M UTC")))
                .unwrap_or_default();
            notes.push(format!(
                "{}     {name}: {}{}",
                theme.paint(Role::Warn, "held"),
                sanitize_terminal(reason),
                theme.paint(Role::Dim, &until)
            ));
        } else if let Some(reason) = &app.wait_reason {
            notes.push(format!(
                "{}  {name}: {}",
                theme.paint(Role::Accent, "waiting"),
                sanitize_terminal(reason)
            ));
        }
    }
    notes
}

/// The markers of an app as one word for a table: `-`, `protected`, `ai-control` or both.
pub fn policy_text(protected: bool, ai_control: bool) -> String {
    match (protected, ai_control) {
        (false, false) => "-".to_string(),
        (true, false) => "protected".to_string(),
        (false, true) => "ai-control".to_string(),
        (true, true) => "protected ai-control".to_string(),
    }
}

/// A value that is only a placeholder (`-`) recedes.
fn quiet_dash(text: String) -> Cell {
    if text == "-" {
        Cell::styled(text, Role::Dim)
    } else {
        Cell::plain(text)
    }
}

/// The header of the restart count: the arrow it always had, or letters where glyphs are off.
fn restarts_header(theme: &Theme) -> &'static str {
    if theme.unicode() {
        "↺"
    } else {
        "RST"
    }
}

/// The cells every status table starts with: id, name, state, restarts.
fn leading_cells(theme: &Theme, info: &AppInfo) -> Vec<Cell> {
    let restarts = info.state.restarts;
    vec![
        Cell::styled(info.spec.id.to_string(), Role::Dim),
        Cell::styled(sanitize_terminal(&info.spec.name), Role::Strong),
        status_badge(theme, info.state.status),
        Cell::styled(
            restarts.to_string(),
            if restarts == 0 { Role::Dim } else { Role::Warn },
        ),
    ]
}

fn pid_text(info: &AppInfo) -> String {
    info.state
        .pid
        .map(|p| p.to_string())
        .unwrap_or_else(|| "-".to_string())
}

/// The status table: who is there, how they are, what they use. The column a narrow terminal
/// loses first has the highest number; name and state always stay.
pub fn status_table(theme: &Theme, apps: &[AppInfo], max: Option<usize>) -> Vec<String> {
    let columns = [
        Column::right("ID", 1),
        Column::left("NAME", 0).flexible(12),
        Column::left("STATUS", 0),
        Column::right(restarts_header(theme), 5),
        Column::right("CPU", 2),
        Column::right("MEM", 3),
        Column::right("UPTIME", 4),
        Column::right("PID", 9),
        Column::left("MODE", 10),
    ];
    let rows: Vec<Vec<Cell>> = apps
        .iter()
        .map(|info| {
            // the numbers of an app without a process are stale values: they recede
            let live = |text: String| {
                if info.state.status.has_child() {
                    Cell::plain(text)
                } else {
                    Cell::styled(text, Role::Dim)
                }
            };
            let mut cells = leading_cells(theme, info);
            cells.extend([
                live(format!("{:.1}%", info.state.cpu_percent)),
                live(format_bytes(info.state.memory_bytes)),
                live(format_duration(info.state.uptime_secs)),
                Cell::styled(pid_text(info), Role::Dim),
                Cell::styled(sanitize_terminal(&info.spec.mode.to_string()), Role::Dim),
            ]);
            cells
        })
        .collect();
    table::render(theme, &columns, &rows, max)
}

/// The status table of `--more`: where each app runs instead of what it uses.
pub fn status_table_extended(theme: &Theme, apps: &[AppInfo], max: Option<usize>) -> Vec<String> {
    let columns = [
        Column::right("ID", 1),
        Column::left("NAME", 0).flexible(12),
        Column::left("STATUS", 0),
        Column::right(restarts_header(theme), 5),
        Column::right("UPTIME", 4),
        Column::right("PID", 9),
        Column::left("MODE", 10),
        Column::right("PORT", 7),
        Column::left("POLICY", 8),
        Column::left("CWD", 6).flexible(12),
    ];
    let rows: Vec<Vec<Cell>> = apps
        .iter()
        .map(|info| {
            // the port the app really listens on, else the one it was given
            let port = info
                .state
                .port
                .or(info.spec.port)
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string());
            let policy = policy_text(info.spec.protected, info.spec.ai_control);
            let cwd = sanitize_terminal(&shorten_path(&info.spec.cwd.display().to_string(), 30));
            let mut cells = leading_cells(theme, info);
            cells.extend([
                Cell::plain(format_duration(info.state.uptime_secs)),
                Cell::styled(pid_text(info), Role::Dim),
                Cell::styled(sanitize_terminal(&info.spec.mode.to_string()), Role::Dim),
                quiet_dash(port),
                if policy == "-" {
                    Cell::styled(policy, Role::Dim)
                } else {
                    Cell::styled(policy, Role::Accent)
                },
                Cell::styled(cwd, Role::Dim),
            ]);
            cells
        })
        .collect();
    table::render(theme, &columns, &rows, max)
}

fn print_no_processes() {
    println!("No processes running");
    print_hint("Start one with: oxidepm start <target>");
}

pub fn print_status_table(apps: &[AppInfo]) {
    if apps.is_empty() {
        print_no_processes();
        return;
    }
    for line in status_table(&style::out(), apps, style::stdout_width()) {
        println!("{line}");
    }
}

/// Shorten a path for display by keeping last components
fn shorten_path(path: &str, max_len: usize) -> String {
    let len = path.chars().count();
    if len <= max_len {
        return path.to_string();
    }

    // Try to show just the last 2 components
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        let shortened = format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]);
        if shortened.chars().count() <= max_len {
            return shortened;
        }
    }

    // Just keep the tail with an ellipsis
    let tail: String = path.chars().skip(len - max_len.saturating_sub(1)).collect();
    format!("…{}", tail)
}

pub fn print_status_table_extended(apps: &[AppInfo]) {
    if is_json_mode() {
        // Include cwd and port in JSON output
        let json_apps: Vec<AppDetailJson> = apps.iter().map(AppDetailJson::from).collect();
        match serde_json::to_string_pretty(&json_apps) {
            Ok(json) => println!("{}", json),
            Err(e) => eprintln!("Error serializing to JSON: {}", e),
        }
        return;
    }

    if apps.is_empty() {
        print_no_processes();
        return;
    }

    for line in status_table_extended(&style::out(), apps, style::stdout_width()) {
        println!("{line}");
    }
}

/// JSON representation of detailed app info
#[derive(Serialize)]
pub struct AppDetailJson {
    pub id: u32,
    pub name: String,
    pub mode: String,
    pub status: String,
    pub pid: Option<u32>,
    pub restarts: u32,
    pub uptime_secs: u64,
    pub cpu_percent: f32,
    pub memory_bytes: u64,
    pub command: String,
    pub cwd: String,
    pub args: Vec<String>,
    pub last_exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub max_memory_mb: Option<u64>,
    pub max_uptime_secs: Option<u64>,
    pub healthy: bool,
    pub protected: bool,
    pub ai_control: bool,
    /// Environment and hook scripts: present only when the user asked to reveal them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<std::collections::BTreeMap<String, String>>,
    /// Secret reference names configured for launch injection (never resolved values).
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub secret_env: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hooks: Option<std::collections::BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reload: Option<ReloadSpec>,
}

/// The configured hook scripts as (name, script) pairs.
fn hook_pairs(info: &AppInfo) -> Vec<(&'static str, &String)> {
    let h = &info.spec.hooks;
    [
        ("on_start", &h.on_start),
        ("on_stop", &h.on_stop),
        ("on_restart", &h.on_restart),
        ("on_crash", &h.on_crash),
        ("on_error", &h.on_error),
    ]
    .into_iter()
    .filter_map(|(name, script)| script.as_ref().map(|s| (name, s)))
    .collect()
}

impl From<&AppInfo> for AppDetailJson {
    fn from(info: &AppInfo) -> Self {
        AppDetailJson {
            id: info.spec.id,
            name: info.spec.name.clone(),
            mode: info.spec.mode.to_string(),
            status: info.state.status.as_str().to_string(),
            pid: info.state.pid,
            restarts: info.state.restarts,
            uptime_secs: info.state.uptime_secs,
            cpu_percent: info.state.cpu_percent,
            memory_bytes: info.state.memory_bytes,
            command: info.spec.command.clone(),
            cwd: info.spec.cwd.display().to_string(),
            args: info.spec.args.clone(),
            last_exit_code: info.state.last_exit_code,
            tags: info.spec.tags.clone(),
            max_memory_mb: info.spec.max_memory_mb,
            max_uptime_secs: info.spec.max_uptime_secs,
            healthy: info.state.healthy,
            protected: info.spec.protected,
            ai_control: info.spec.ai_control,
            env: None,
            secret_env: info.spec.secret_env.clone(),
            hooks: None,
            reload: None,
        }
    }
}

/// Print one app. `reveal` includes the environment and hooks, and asks the daemon for the
/// actual reload commands in place of their markers.
pub fn print_app_detail(info: &AppInfo, reveal: bool) {
    if is_json_mode() {
        let mut json_detail = AppDetailJson::from(info);
        json_detail.reload = info.spec.reload.clone();
        if reveal {
            json_detail.env = Some(info.spec.env.clone().into_iter().collect());
            json_detail.hooks = Some(
                hook_pairs(info)
                    .into_iter()
                    .map(|(name, script)| (name.to_string(), script.clone()))
                    .collect(),
            );
        }
        match serde_json::to_string_pretty(&json_detail) {
            Ok(json) => println!("{}", json),
            Err(e) => eprintln!("Error serializing to JSON: {}", e),
        }
        return;
    }

    for line in app_detail(&style::out(), info, reveal) {
        println!("{line}");
    }
}

/// A labelled value of a detail view.
pub struct Field {
    pub label: String,
    pub value: String,
    pub role: Option<Role>,
}

pub(crate) fn reload_fields(reload: &ReloadSpec) -> Vec<Field> {
    let mut fields = Vec::new();
    for (label, command) in [
        ("Reload Drain Command", &reload.drain_cmd),
        ("Reload Ready Command", &reload.ready_cmd),
    ] {
        if let Some(command) = command {
            fields.push(Field::new(label, sanitize_terminal(command)));
        }
    }
    fields.push(Field::new(
        "Reload Drain Timeout",
        format!("{}s", reload.drain_timeout_secs),
    ));
    fields.push(Field::new(
        "Reload Ready Timeout",
        format!("{}s", reload.ready_timeout_secs),
    ));
    fields
}

impl Field {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Field {
        Field {
            label: label.into(),
            value: value.into(),
            role: None,
        }
    }

    pub fn styled(label: impl Into<String>, value: impl Into<String>, role: Role) -> Field {
        Field {
            role: Some(role),
            ..Field::new(label, value)
        }
    }
}

/// Groups of labelled values as lines: `Label:  value`, the values in one column, a blank line
/// between groups. Labels are dim, so the values are what the eye lands on.
pub fn field_lines(theme: &Theme, groups: &[Vec<Field>]) -> Vec<String> {
    let width = groups
        .iter()
        .flatten()
        .map(|f| f.label.chars().count() + 1)
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for group in groups.iter().filter(|g| !g.is_empty()) {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        for field in group {
            let label = format!("{}:", field.label);
            let pad = " ".repeat(width.saturating_sub(label.chars().count()) + 2);
            let value = match field.role {
                Some(role) => theme.paint(role, &field.value),
                None => field.value.clone(),
            };
            lines.push(format!("{}{pad}{value}", theme.paint(Role::Dim, &label)));
        }
    }
    lines
}

/// The detail view of one app: how it is, what it runs, its limits, and (with `reveal`) its
/// environment and hooks.
pub fn app_detail(theme: &Theme, info: &AppInfo, reveal: bool) -> Vec<String> {
    let badge = status_badge(theme, info.state.status);
    let state = vec![
        Field::styled("Name", info.spec.name.clone(), Role::Strong),
        Field::new("ID", info.spec.id.to_string()),
        Field::new("Mode", info.spec.mode.to_string()),
        Field {
            label: "Status".into(),
            value: badge.text,
            role: badge.role,
        },
        Field::new(
            "PID",
            info.state
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string()),
        ),
        Field::new("Restarts", info.state.restarts.to_string()),
        Field::new("Uptime", format_duration(info.state.uptime_secs)),
        Field::new("CPU", format!("{:.1}%", info.state.cpu_percent)),
        Field::new("Memory", format_bytes(info.state.memory_bytes)),
    ];

    let mut command = vec![
        Field::new("Command", info.spec.command.clone()),
        Field::new("CWD", info.spec.cwd.display().to_string()),
    ];
    if !info.spec.args.is_empty() {
        command.push(Field::new("Args", format!("{:?}", info.spec.args)));
    }
    if !info.spec.tags.is_empty() {
        command.push(Field::new("Tags", format!("{:?}", info.spec.tags)));
    }
    for (key, reference) in &info.spec.secret_env {
        command.push(Field::new("Secret Env", format!("{key} -> {reference}")));
    }

    let mut limits = Vec::new();
    if let Some(max_mem) = info.spec.max_memory_mb {
        limits.push(Field::new("Max Memory", format!("{max_mem}MB")));
    }
    if let Some(max_uptime) = info.spec.max_uptime_secs {
        limits.push(Field::new("Max Uptime", format_duration(max_uptime)));
    }
    if let Some(code) = info.state.last_exit_code {
        limits.push(Field::new("Last Exit", code.to_string()));
    }
    if info.spec.protected || info.spec.ai_control {
        limits.push(Field::styled(
            "Policy",
            policy_text(info.spec.protected, info.spec.ai_control),
            Role::Accent,
        ));
    }

    let mut revealed = Vec::new();
    if reveal {
        let mut env: Vec<_> = info.spec.env.iter().collect();
        env.sort();
        for (key, value) in env {
            revealed.push(Field::new("Env", format!("{key}={value}")));
        }
        for (name, script) in hook_pairs(info) {
            revealed.push(Field::new(format!("Hook {name}"), script.clone()));
        }
    }
    let reload = info
        .spec
        .reload
        .as_ref()
        .map_or_else(Vec::new, reload_fields);
    field_lines(theme, &[state, command, limits, reload, revealed])
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1}G", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1}M", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.0}K", bytes as f64 / 1024.0)
    } else if bytes > 0 {
        format!("{}B", bytes)
    } else {
        "0B".to_string()
    }
}

pub fn format_duration(secs: u64) -> String {
    if secs >= 86400 {
        let days = secs / 86400;
        let hours = (secs % 86400) / 3600;
        format!("{}d {}h", days, hours)
    } else if secs >= 3600 {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        format!("{}h {}m", hours, mins)
    } else if secs >= 60 {
        let mins = secs / 60;
        let s = secs % 60;
        format!("{}m {}s", mins, s)
    } else {
        format!("{}s", secs)
    }
}

pub fn print_success(message: &str) {
    println!("{} {}", style::out().mark_ok(), message);
}

/// The last message `print_error` wrote, so the same words are not said twice on a terminal.
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

pub fn print_error(message: &str) {
    eprintln!("{} {}", style::err().mark_error(), message);
    if let Ok(mut last) = LAST_ERROR.lock() {
        *last = Some(message.to_string());
    }
}

/// The error a command ended with. Pipes and files get the `Error: ...` line they always got.
/// A terminal gets it as an error line like any other, unless the command already printed
/// these very words.
pub fn print_failure(message: &str) {
    let theme = style::err();
    if !theme.styled() {
        eprintln!("Error: {message}");
        return;
    }
    let said = LAST_ERROR
        .lock()
        .is_ok_and(|last| last.as_deref() == Some(message));
    if !said {
        eprintln!("{} {}", theme.mark_error(), message);
    }
}

pub fn print_info(message: &str) {
    println!("{} {}", style::out().mark_info(), message);
}

/// A next step, shown on a terminal only: scripts never see it.
pub fn print_hint(message: &str) {
    let theme = style::out();
    if theme.styled() {
        println!("  {}", theme.paint(Role::Dim, message));
    }
}

/// Print logs in JSON format if enabled
pub fn print_logs(lines: &[String]) {
    if is_json_mode() {
        match serde_json::to_string_pretty(&lines) {
            Ok(json) => println!("{}", json),
            Err(e) => eprintln!("Error serializing to JSON: {}", e),
        }
        return;
    }

    for line in lines {
        println!("{}", line);
    }
}

/// Show the plan of a rehearsal. With `--json` the output is the plan itself. A plan the policy
/// refuses is shown and returned as an error (exit code 1), like the real request would be.
pub fn print_plan(plan: &DryRunPlan) -> anyhow::Result<()> {
    if is_json_mode() {
        println!("{}", serde_json::to_string_pretty(plan)?);
    } else {
        let theme = style::out();
        match &plan.decision {
            PolicyDecision::Allow => println!(
                "{} Dry run of '{}': this is what would happen. Nothing was changed.",
                theme.mark_info(),
                sanitize_terminal(&plan.op)
            ),
            PolicyDecision::Deny { code, message } => println!(
                "{} Dry run of '{}': refused ({}): {}",
                theme.mark_error(),
                sanitize_terminal(&plan.op),
                sanitize_terminal(code.as_str()),
                sanitize_terminal(message)
            ),
        }
        if plan.items.is_empty() && matches!(plan.decision, PolicyDecision::Allow) {
            println!("  (nothing to do)");
        }
        let width = plan
            .items
            .iter()
            .map(|i| i.action.chars().count())
            .max()
            .unwrap_or(0);
        for item in &plan.items {
            let order = item
                .order
                .map(|o| format!(" [step {o}]"))
                .unwrap_or_default();
            let detail = item
                .detail
                .as_deref()
                .map(|d| format!("  {}", sanitize_terminal(d)))
                .unwrap_or_default();
            let action = sanitize_terminal(&item.action);
            let pad = " ".repeat(width.saturating_sub(action.chars().count()));
            println!(
                "  {}{pad}  {}{}{}",
                theme.paint(Role::Accent, &action),
                theme.paint(Role::Strong, &sanitize_terminal(&item.name)),
                theme.paint(Role::Dim, &order),
                theme.paint(Role::Dim, &detail),
            );
        }
        for warning in &plan.warnings {
            println!("  {} {}", theme.mark_warn(), sanitize_terminal(warning));
        }
    }
    match &plan.decision {
        PolicyDecision::Allow => Ok(()),
        PolicyDecision::Deny { message, .. } => anyhow::bail!("{}", message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidepm_core::{AppSpec, RunState, Runtime};
    use std::path::PathBuf;

    #[test]
    fn shorten_path_handles_multibyte_paths() {
        let long = format!("/{}", "é".repeat(40));
        let s = shorten_path(&long, 30);
        assert!(s.chars().count() <= 30);
        assert!(s.starts_with('…'));

        let nested = "/home/用户/项目/一个很长的目录名称/另一个很长的目录名称/应用";
        let s = shorten_path(nested, 20);
        assert!(s.chars().count() <= 20, "{s}");
    }

    #[test]
    fn shorten_path_keeps_ascii_behaviour() {
        assert_eq!(shorten_path("/a/b", 30), "/a/b");
        assert_eq!(
            shorten_path("/very/long/path/to/some/app", 14),
            "…/some/app"
        );
    }

    fn snapshot_json(name: &str, extra: serde_json::Value) -> AppStatusSnapshot {
        let mut row = serde_json::json!({
            "id": 1, "name": name, "state": "stopped", "desired": "stopped", "pid": null,
            "tree": {"process_count": 0, "cpu_percent": 0.0, "memory_bytes": 0},
            "seconds_since_output": null, "restarts": 0,
            "health": {"healthy": true, "last_check_at": null, "failures": 0}, "last_exit": null,
        });
        for (key, value) in extra.as_object().unwrap() {
            row[key] = value.clone();
        }
        serde_json::from_value(row).unwrap()
    }

    #[test]
    fn status_notes_name_held_and_waiting_apps_only() {
        let plain = snapshot_json("web", serde_json::json!({}));
        let held = snapshot_json(
            "worker",
            serde_json::json!({"hold_reason": "maintenance", "hold_until": "2030-01-01T12:00:00Z"}),
        );
        let open_hold = snapshot_json(
            "cron",
            serde_json::json!({"hold_reason": "disk\u{1b}[2Kfull"}),
        );
        let waiting = snapshot_json("api", serde_json::json!({"wait_reason": "waiting for db"}));
        let apps = [plain, held, open_hold, waiting];
        let notes = status_notes(&Theme::PLAIN, &apps);
        assert_eq!(
            notes,
            vec![
                "held     worker: maintenance (until 2030-01-01 12:00 UTC)".to_string(),
                "held     cron: disk\u{FFFD}[2Kfull".to_string(),
                "waiting  api: waiting for db".to_string(),
            ]
        );
        // on a terminal the same words, with the label and the name set off
        let styled = status_notes(&Theme::detect(&|_| None, true), &apps);
        assert_eq!(
            styled[0],
            "\x1b[33mheld\x1b[0m     \x1b[1mworker\x1b[0m: maintenance\x1b[2m (until 2030-01-01 12:00 UTC)\x1b[0m"
        );
        assert_eq!(
            styled[2],
            "\x1b[34mwaiting\x1b[0m  \x1b[1mapi\x1b[0m: waiting for db"
        );
    }

    fn create_test_app_info() -> AppInfo {
        let mut spec = AppSpec::new(
            "test-app".to_string(),
            Runtime::from_static("node"),
            "server.js".to_string(),
            PathBuf::from("/app"),
        )
        .with_tags(vec!["web".to_string(), "production".to_string()])
        .with_max_memory(512)
        .with_max_uptime(86400);

        // Simulate the ID being assigned
        spec.id = 1;

        let mut state = RunState::running(1, 1234);
        state.uptime_secs = 3600;
        state.cpu_percent = 15.5;
        state.memory_bytes = 128 * 1024 * 1024;

        AppInfo::new(spec, state)
    }

    #[test]
    fn test_json_mode_toggle() {
        // Initially off
        set_json_mode(false);
        assert!(!is_json_mode());

        // Turn on
        set_json_mode(true);
        assert!(is_json_mode());

        // Turn off again
        set_json_mode(false);
        assert!(!is_json_mode());
    }

    #[test]
    fn the_status_table_shows_the_app_in_plain_text() {
        let info = create_test_app_info();
        assert_eq!(
            status_table(&Theme::PLAIN, std::slice::from_ref(&info), None),
            [
                "ID  NAME      STATUS  ↺    CPU     MEM  UPTIME   PID  MODE",
                " 1  test-app  online  0  15.5%  128.0M   1h 0m  1234  node",
            ]
        );
    }

    #[test]
    fn every_state_has_its_word_and_a_badge_on_a_terminal() {
        let terminal = Theme::detect(&|_| None, true);
        let ascii = Theme::detect(&|key| (key == "LANG").then(|| "C".to_string()), true);
        for (status, word, badge) in [
            (AppStatus::Running, "online", "\x1b[32m● online\x1b[0m"),
            (AppStatus::Stopped, "stopped", "\x1b[2m○ stopped\x1b[0m"),
            (AppStatus::Errored, "errored", "\x1b[1;31m✗ errored\x1b[0m"),
            (AppStatus::Starting, "starting", "\x1b[33m◌ starting\x1b[0m"),
            (AppStatus::Stopping, "stopping", "\x1b[33m◌ stopping\x1b[0m"),
            (AppStatus::Building, "building", "\x1b[34m◌ building\x1b[0m"),
            (AppStatus::Waiting, "waiting", "\x1b[34m◌ waiting\x1b[0m"),
            (AppStatus::Backoff, "backoff", "\x1b[33m↻ backoff\x1b[0m"),
            (
                AppStatus::Unhealthy,
                "unhealthy",
                "\x1b[31m▲ unhealthy\x1b[0m",
            ),
        ] {
            assert_eq!(status_word(status), word);
            // pipes and NO_COLOR: the word and nothing else
            assert_eq!(status_badge(&Theme::PLAIN, status).text, word);
            let cell = status_badge(&terminal, status);
            assert_eq!(terminal.paint(cell.role.unwrap(), &cell.text), badge);
            // no glyph where the locale cannot draw one
            assert_eq!(status_badge(&ascii, status).text, word);
        }
    }

    #[test]
    fn the_detail_view_lines_its_values_up() {
        let info = create_test_app_info();
        assert_eq!(
            app_detail(&Theme::PLAIN, &info, false),
            [
                "Name:        test-app",
                "ID:          1",
                "Mode:        node",
                "Status:      online",
                "PID:         1234",
                "Restarts:    0",
                "Uptime:      1h 0m",
                "CPU:         15.5%",
                "Memory:      128.0M",
                "",
                "Command:     server.js",
                "CWD:         /app",
                "Tags:        [\"web\", \"production\"]",
                "",
                "Max Memory:  512MB",
                "Max Uptime:  1d 0h",
            ]
        );
        let styled = app_detail(&Theme::detect(&|_| None, true), &info, false);
        assert_eq!(
            styled[0],
            "\x1b[2mName:\x1b[0m        \x1b[1mtest-app\x1b[0m"
        );
        assert_eq!(
            styled[3],
            "\x1b[2mStatus:\x1b[0m      \x1b[32m● online\x1b[0m"
        );
    }

    #[test]
    fn the_detail_view_shows_environment_and_hooks_only_when_revealed() {
        let mut info = create_test_app_info();
        info.spec.env.insert("FOO".into(), "bar".into());
        info.spec.hooks.on_start = Some("echo up".into());
        let hidden = app_detail(&Theme::PLAIN, &info, false).join("\n");
        assert!(!hidden.contains("FOO") && !hidden.contains("echo up"));
        let shown = app_detail(&Theme::PLAIN, &info, true);
        assert!(
            shown.contains(&"Env:            FOO=bar".to_string()),
            "{shown:?}"
        );
        assert!(
            shown.contains(&"Hook on_start:  echo up".to_string()),
            "{shown:?}"
        );
    }

    #[test]
    fn test_app_detail_json_from_app_info() {
        let info = create_test_app_info();
        let json_detail = AppDetailJson::from(&info);

        assert_eq!(json_detail.id, 1);
        assert_eq!(json_detail.name, "test-app");
        assert_eq!(json_detail.mode, "node");
        assert_eq!(json_detail.command, "server.js");
        assert_eq!(json_detail.cwd, "/app");
        assert_eq!(json_detail.tags, vec!["web", "production"]);
        assert_eq!(json_detail.max_memory_mb, Some(512));
        assert_eq!(json_detail.max_uptime_secs, Some(86400));
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(59), "59s");
        assert_eq!(format_duration(60), "1m 0s");
        assert_eq!(format_duration(3599), "59m 59s");
        assert_eq!(format_duration(3600), "1h 0m");
        assert_eq!(format_duration(3661), "1h 1m");
        assert_eq!(format_duration(86400), "1d 0h");
        assert_eq!(format_duration(90061), "1d 1h");
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(0), "0B");
        assert_eq!(format_bytes(512), "512B");
        assert_eq!(format_bytes(1024), "1K");
        assert_eq!(format_bytes(1024 * 1024), "1.0M");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0G");
        assert_eq!(format_bytes(128 * 1024 * 1024), "128.0M");
    }
}

#[cfg(test)]
mod hold_note_tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    fn held(until: DateTime<Utc>) -> AppStatusSnapshot {
        let mut row: AppStatusSnapshot = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "worker", "state": "stopped", "desired": "stopped", "pid": null,
            "tree": {"process_count": 0, "cpu_percent": 0.0, "memory_bytes": 0},
            "seconds_since_output": null, "restarts": 0, "hold_reason": "maintenance",
            "health": {"healthy": true, "last_check_at": null, "failures": 0}, "last_exit": null,
        }))
        .unwrap();
        row.hold_until = Some(until);
        row
    }

    #[test]
    fn the_hold_note_names_the_utc_minute_of_the_expiry() {
        let base = 1_796_906_096; // 2026-12-10T12:34:56Z
        for ((secs, nanos), want) in [
            ((base, 0), "(until 2026-12-10 12:34 UTC)"),
            ((base, 999_999_999), "(until 2026-12-10 12:34 UTC)"),
            ((base + 3, 0), "(until 2026-12-10 12:34 UTC)"),
            ((base + 4, 0), "(until 2026-12-10 12:35 UTC)"),
            ((0, 0), "(until 1970-01-01 00:00 UTC)"),
            ((4_102_444_799, 500_000_000), "(until 2099-12-31 23:59 UTC)"),
        ] {
            let notes = status_notes(&Theme::PLAIN, &[held(at(secs, nanos))]);
            assert_eq!(notes, vec![format!("held     worker: maintenance {want}")]);
        }
    }
}
