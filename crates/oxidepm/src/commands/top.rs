//! Top command — real-time process resource monitor

use anyhow::{bail, Result};
use oxidepm_core::AppInfo;
use oxidepm_ipc::{Request, Response};
use std::io::Write;

use crate::output::{is_json_mode, status_table};
use crate::style::{self, Role, Theme};

/// The lines of a frame that are not table rows: title, blank, header, blank, footer.
const FRAME_LINES: usize = 5;

pub async fn execute() -> Result<()> {
    // top redraws a live screen; there is no meaningful single JSON document.
    if is_json_mode() {
        bail!("`top` is an interactive view and does not support --json (use `status --json`)");
    }

    let client = super::get_client();
    let theme = style::out();
    // a pipe or a file gets the frames one after another, with no cursor movement at all
    let screen = style::stdout_is_screen();
    let mut first = true;

    loop {
        let response = super::send(&client, &Request::Status).await?;

        match response {
            Response::Status { mut apps } => {
                // Sort by CPU descending
                apps.sort_by(|a, b| {
                    b.state
                        .cpu_percent
                        .partial_cmp(&a.state.cpu_percent)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });

                let size = style::stdout_size();
                let lines = frame(&theme, &apps, size);
                let mut out = std::io::stdout().lock();
                if screen {
                    // the whole screen once, then only what changed: home, overwrite each line
                    // and clear what is left of it, then clear below (no flicker)
                    let start = if first { "\x1B[2J\x1B[H" } else { "\x1B[H" };
                    write!(out, "{start}")?;
                    for line in &lines {
                        writeln!(out, "{line}\x1B[K")?;
                    }
                    write!(out, "\x1B[J")?;
                } else {
                    if !first {
                        writeln!(out)?;
                    }
                    for line in &lines {
                        writeln!(out, "{line}")?;
                    }
                }
                out.flush()?;
                first = false;
            }
            Response::Error { message, .. } => bail!(message),
            _ => bail!("Unexpected response from daemon"),
        }

        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// One frame: the title with the counts, the status table (as many rows as the terminal has
/// room for) and how to leave.
fn frame(theme: &Theme, apps: &[AppInfo], size: Option<(usize, usize)>) -> Vec<String> {
    let running = apps.iter().filter(|a| a.state.status.has_child()).count();
    let dash = if theme.unicode() { "—" } else { "-" };
    let mut lines = vec![
        format!(
            "{} {}",
            theme.paint(Role::Heading, "oxidepm top"),
            theme.paint(
                Role::Dim,
                &format!("{dash} {} processes ({running} running)", apps.len())
            )
        ),
        String::new(),
    ];
    let room = size.map(|(_, rows)| rows.saturating_sub(FRAME_LINES + 1).max(1));
    let shown = room.map_or(apps.len(), |room| apps.len().min(room));
    if apps.is_empty() {
        lines.push(theme.paint(Role::Dim, "No processes running"));
    } else {
        lines.extend(status_table(
            theme,
            &apps[..shown],
            size.map(|(columns, _)| columns),
        ));
    }
    if shown < apps.len() {
        lines.push(theme.paint(
            Role::Dim,
            &format!("{} more (the terminal is too short)", apps.len() - shown),
        ));
    }
    lines.push(String::new());
    lines.push(theme.paint(
        Role::Dim,
        &format!("Refreshing every 2s {dash} Ctrl+C to exit"),
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidepm_core::{AppSpec, AppStatus, RunState, Runtime};

    fn app(id: u32, name: &str, status: AppStatus) -> AppInfo {
        let mut spec = AppSpec::new(name.into(), Runtime::CMD, "sleep".into(), "/srv".into());
        spec.id = id;
        let mut state = RunState::new(id);
        state.status = status;
        if status == AppStatus::Running {
            state.pid = Some(4000 + id);
            state.cpu_percent = 1.5;
            state.memory_bytes = 3 * 1024 * 1024;
            state.uptime_secs = 125;
        }
        AppInfo::new(spec, state)
    }

    #[test]
    fn a_frame_without_a_terminal_is_plain_text() {
        let apps = [
            app(1, "web", AppStatus::Running),
            app(2, "worker", AppStatus::Stopped),
        ];
        assert_eq!(
            frame(&Theme::PLAIN, &apps, None),
            [
                "oxidepm top — 2 processes (1 running)",
                "",
                "ID  NAME    STATUS   ↺   CPU   MEM  UPTIME   PID  MODE",
                " 1  web     online   0  1.5%  3.0M   2m 5s  4001  cmd",
                " 2  worker  stopped  0  0.0%    0B      0s     -  cmd",
                "",
                "Refreshing every 2s — Ctrl+C to exit",
            ]
        );
        assert_eq!(frame(&Theme::PLAIN, &[], None)[2], "No processes running");
    }

    #[test]
    fn a_short_terminal_shows_the_rows_that_fit_and_says_how_many_are_left() {
        let apps: Vec<AppInfo> = (1..=20)
            .map(|id| app(id, &format!("app-{id}"), AppStatus::Running))
            .collect();
        let lines = frame(&Theme::PLAIN, &apps, Some((80, 12)));
        assert!(lines.len() <= 12, "{lines:#?}");
        assert!(lines
            .iter()
            .any(|l| l == "14 more (the terminal is too short)"));
        // and a narrow one keeps name and state
        let narrow = frame(&Theme::PLAIN, &apps, Some((24, 40)));
        assert!(narrow[2].contains("NAME") && narrow[2].contains("STATUS"));
        assert!(narrow.iter().all(|l| crate::table::width(l) <= 40));
    }
}
