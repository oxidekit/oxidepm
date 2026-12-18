//! Measure backoff, CPU use, and cancellation on a daemon with a crashing child.

use std::fs;
use std::thread;
use std::time::Instant;

use oxidepm_core::{AppStatus, RunState};
use oxidepm_time::Timestamp;

use super::*;
use crate::chaos::{kill9, restart_on, wait_for, Marker};
use crate::common::Harness;

const WINDOW: Duration = Duration::from_secs(5);
const KILL_TIMEOUT_MS: u64 = 2_000;
const APP: &str = "crash-loop";

fn run_crasher(daemon: &DaemonProc, case: &Case, marker: &Marker, base: u64, cap: u64) {
    let script = format!(
        "printf '%s\\n' \"$$\" >> launches; exit 1 # {}",
        marker.duration()
    );
    let mut spec = case.shell(APP, script);
    spec.kill_timeout_ms = KILL_TIMEOUT_MS;
    spec.restart_policy.max_restarts = 32;
    spec.restart_policy.restart_delay_ms = base;
    spec.restart_policy.max_restart_delay_ms = cap;
    start(daemon, &spec);
}

fn state(daemon: &DaemonProc) -> RunState {
    let app = status(daemon)
        .into_iter()
        .find(|app| app.spec.name == APP)
        .expect("crasher registered");
    app.state
}

fn wait_for_attempt(daemon: &DaemonProc, attempt: u32) -> RunState {
    wait_for(&format!("backoff attempt {attempt}"), POLL, || {
        let state = state(daemon);
        assert!(
            state.restarts <= attempt,
            "missed backoff attempt {attempt}: {state:?}"
        );
        (state.backoff_attempt == attempt).then_some(state)
    })
}

fn cpu_ticks(pid: u32) -> u64 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).expect("read daemon stat");
    // The parenthesized command can contain spaces. Count from field 3 (the process state).
    let (_, fields) = stat.rsplit_once(')').expect("end of command name");
    fields
        .split_whitespace()
        .skip(11)
        .take(2)
        .map(|n| n.parse::<u64>().unwrap())
        .sum()
}

fn assert_cheap(start: Instant, initial_ticks: u64, pid: u32) {
    let cpu = cpu_ticks(pid) - initial_ticks;
    // SAFETY: sysconf reads the platform's clock tick rate without using any pointers.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    assert!(hz > 0);
    let wall = start.elapsed();
    assert!(wall >= WINDOW);
    let share = cpu as f64 / hz as f64 / wall.as_secs_f64();
    eprintln!(
        "daemon CPU over {wall:?}: {:.2}% of one core",
        share * 100.0
    );
    assert!(
        share < 0.25,
        "daemon used {:.2}% of one core",
        share * 100.0
    );
}

#[test]
fn restart_storm_backs_off_and_stays_cheap() {
    let case = Case::new();
    let mut daemon = restart_on(&case.home);
    let marker = Marker::new();
    let initial_ticks = cpu_ticks(daemon.pid());
    let start = Instant::now();
    run_crasher(&daemon, &case, &marker, 400, 1_200);

    let mut previous_launch: Option<Timestamp> = None;
    let mut previous_deadline: Option<Timestamp> = None;
    let mut delays = Vec::new();
    for attempt in 1..=5 {
        let state = wait_for_attempt(&daemon, attempt);
        assert_eq!(state.status, AppStatus::Backoff, "{state:?}");
        assert_eq!(state.last_exit_code, Some(1), "{state:?}");
        assert_eq!(state.restarts, attempt, "{state:?}");
        let at = state.started_at.expect("launch time before backoff");
        if let (Some(previous), Some(deadline)) = (previous_launch, previous_deadline) {
            let elapsed = (at - previous).as_millis();
            assert!(
                at >= deadline,
                "relaunched at {} before backoff ended at {}",
                at.display_utc(),
                deadline.display_utc()
            );
            delays.push(elapsed);
        }
        previous_launch = Some(at);
        previous_deadline = Some(state.backoff_until.expect("backoff deadline"));
    }
    eprintln!("observed restart delays (ms): {delays:?}");
    for (&actual, expected) in delays.iter().zip([400, 800, 1_200, 1_200]) {
        assert!(
            (expected..=expected + 500).contains(&actual),
            "expected {expected} ms plus scheduling time: {delays:?}"
        );
    }
    assert!(
        delays.windows(2).all(|pair| pair[1] + 250 >= pair[0]),
        "restart delays shrank: {delays:?}"
    );

    thread::sleep(WINDOW.saturating_sub(start.elapsed()));
    assert_cheap(start, initial_ticks, daemon.pid());
    let stopped = Instant::now();
    stop(&daemon, APP);
    assert!(stopped.elapsed() < Duration::from_millis(KILL_TIMEOUT_MS));
    let state = state(&daemon);
    assert_eq!(state.status, AppStatus::Stopped, "{state:?}");
    assert_eq!(state.pid, None, "{state:?}");
    assert_eq!(state.backoff_until, None, "{state:?}");
    let launches = case.dir().join("launches");
    let count = Harness::line_count(&launches);
    assert!(count >= 5, "only {count} launches");
    thread::sleep(Duration::from_millis(1_300));
    assert_eq!(
        Harness::line_count(&launches),
        count,
        "a restart fired after stop"
    );
    marker.assert_pids(&[]);
    shutdown(&mut daemon);
}

#[test]
fn kill_in_backoff_does_not_busy_loop() {
    let case = Case::new();
    let mut daemon = restart_on(&case.home);
    let marker = Marker::new();
    run_crasher(&daemon, &case, &marker, 1_100, 3_500);
    let before = wait_for_attempt(&daemon, 3);
    assert_eq!(before.pid, None, "{before:?}");
    assert!(before.backoff_until.unwrap() > Timestamp::now());
    kill9(&mut daemon);

    let launches = case.dir().join("launches");
    let initial = Harness::line_count(&launches);
    assert_eq!(initial, 3, "the daemon died in its third backoff");
    let start = Instant::now();
    let mut recovered = restart_on(&case.home);
    let first = wait_for_attempt(&recovered, 1);
    assert_eq!(
        first.restarts, 1,
        "the daemon starts a new backoff sequence: {first:?}"
    );
    assert!(first.backoff_until.unwrap() > Timestamp::now());

    // A boot launch and at most two relaunches fit before 1.1 + 2.2 + 3.5 seconds.
    thread::sleep(WINDOW.saturating_sub(start.elapsed()));
    let observed = Harness::line_count(&launches) - initial;
    let after = state(&recovered);
    eprintln!(
        "launches in recovery window: {observed}, restarts: {}",
        after.restarts
    );
    assert!(
        (1..=3).contains(&observed),
        "{observed} launches in the recovery window"
    );
    assert!((1..=3).contains(&after.restarts), "{after:?}");
    stop(&recovered, APP);
    marker.assert_pids(&[]);
    shutdown(&mut recovered);
}
