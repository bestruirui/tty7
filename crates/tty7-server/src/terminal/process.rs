use std::collections::HashMap;
#[cfg(unix)]
use sysinfo::ProcessesToUpdate;
use sysinfo::{Pid, ProcessRefreshKind, RefreshKind, System, UpdateKind};

use port_scan_status::Status as PortScan;
use tty7_proto::v1::{ListeningPort, PaneProcesses, PortScanStatus, ProcessInfo, port_scan_status};

const MAX_DEPTH: u8 = 6;

/// How many processes the panel is asked to draw.
const MAX_PROCS: usize = 64;

/// How far the walk itself goes before it calls the tree pathological.
///
/// This is deliberately far above `MAX_PROCS`, and the gap is the point. The
/// walk is depth-first over children sorted by ascending pid, so capping it at
/// the number of rows the panel wants meant one busy early branch — a build,
/// a container runtime, an agent's worker pool — could consume the whole
/// budget before the traversal ever reached the pane's newest child. A server
/// someone just started is the *last* pid in that ordering, so the one process
/// the Ports section exists for was the one most likely to fall off the end,
/// and it fell off silently. The port probe is asked about everything the walk
/// found; only the list handed to the panel is cut back to `MAX_PROCS`.
const MAX_TREE: usize = 512;

pub fn snapshot(shell_pid: u32, fg_pgid: Option<i32>) -> PaneProcesses {
    let kind = ProcessRefreshKind::nothing()
        .without_tasks()
        .with_cpu()
        .with_memory()
        .with_exe(UpdateKind::Always)
        .with_user(UpdateKind::Always);
    let system = match System::new_with_specifics(RefreshKind::nothing().with_processes(kind)) {
        Ok(system) => system,
        Err(error) => {
            return finish(
                Vec::new(),
                Vec::new(),
                PortScan::Unavailable(port_scan_status::Unavailable {
                    reason: Some(error.to_string()),
                }),
            );
        }
    };
    let table = system
        .processes()
        .iter()
        .map(|(pid, process)| {
            let pid = pid.as_u32();
            let name = process
                .exe()
                .and_then(|path| path.file_name())
                .unwrap_or(process.name())
                .to_string_lossy()
                .into_owned();
            #[cfg(unix)]
            let (pgid, uid) = (
                unsafe { libc::getpgid(pid as i32) } as u32,
                process
                    .effective_user_id()
                    .or_else(|| process.user_id())
                    .map(|id| **id)
                    .unwrap_or_else(current_uid),
            );
            #[cfg(not(unix))]
            let (pgid, uid) = (0, 0);
            (
                pid,
                Row {
                    ppid: process.parent().map_or(0, |id| id.as_u32()),
                    pgid,
                    uid,
                    name,
                },
            )
        })
        .collect();
    let procs = walk(&table, shell_pid, fg_pgid);
    let (ports, mut probe) = listening_ports(&procs);
    let me = current_uid();
    if matches!(probe, PortScan::Complete(_))
        && me != 0
        && procs.iter().any(|p| table[&p.pid.unwrap()].uid != me)
    {
        probe = PortScan::Restricted(Default::default());
    }
    if let PortScan::Unavailable(detail) = &probe {
        note_probe_failure(shell_pid, detail.reason.as_deref().unwrap());
    }
    let mut result = finish(procs, ports, probe);
    for row in &mut result.processes {
        let process = &system.processes()[&Pid::from_u32(row.pid.unwrap())];
        let millis = process.accumulated_cpu_time();
        row.cpu_time = Some(pbjson_types::Duration {
            seconds: (millis / 1000) as i64,
            nanos: ((millis % 1000) * 1_000_000) as i32,
        });
        row.rss = Some(process.memory());
        row.started = Some(process.start_time());
    }
    result
}

/// How long the same probe failure waits before it is written down again.
///
/// `snapshot` answers one `QueryProcs`, and the Info panel sends one every two
/// seconds for as long as it is open — a probe that cannot run now will not
/// have started working two seconds later. Logging every attempt turns one
/// standing fact into thirty lines a minute in a file that truncates itself at
/// 4 MiB, which costs the reporter the rest of the session they turned logging
/// on to capture. Once a minute still leaves a trail for a failure that
/// outlives the panel.
const PROBE_LOG_GAP: std::time::Duration = std::time::Duration::from_secs(60);

fn note_probe_failure(shell_pid: u32, detail: &str) {
    static LAST: std::sync::Mutex<Option<(String, std::time::Instant)>> =
        std::sync::Mutex::new(None);
    let line = format!("listening-port probe failed for pane shell {shell_pid}: {detail}");
    let Ok(mut last) = LAST.lock() else { return };
    if probe_log_due(&mut last, &line, std::time::Instant::now(), PROBE_LOG_GAP) {
        log::warn!("{line}");
    }
}

/// Whether `line` is worth a log entry now, given what was written last.
///
/// A line that has not been said before is always worth saying — a probe that
/// starts failing for a second reason, or a second pane failing for the same
/// one, is news. Repeating one is worth it only once per `gap`.
fn probe_log_due(
    last: &mut Option<(String, std::time::Instant)>,
    line: &str,
    now: std::time::Instant,
    gap: std::time::Duration,
) -> bool {
    if let Some((said, at)) = last.as_ref() {
        if said == line && now.duration_since(*at) < gap {
            return false;
        }
    }
    *last = Some((line.to_string(), now));
    true
}

/// The answer as the panel gets it: the process list trimmed to what a sidebar
/// can show, and the ports left whole.
///
/// Trimming here rather than in `walk` is what keeps a port owned by the 100th
/// process in the tree on screen — the row names its owner out of the full
/// list, so cutting the list afterwards costs the panel a process row it had
/// no room for and costs the Ports section nothing.
fn finish(
    mut procs: Vec<ProcessInfo>,
    ports: Vec<ListeningPort>,
    probe: PortScan,
) -> PaneProcesses {
    procs.truncate(MAX_PROCS);
    PaneProcesses {
        processes: procs,
        ports,
        port_scan: Some(PortScanStatus {
            status: Some(probe),
        }),
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: `getuid` reads the calling process's own credentials and cannot
    // fail.
    unsafe { libc::geteuid() }
}

/// Windows has no uid, and its port probe is a kernel table rather than a
/// subprocess with an identity — `Row::uid` is 0 there and so is this, so the
/// check above is a constant false.
#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}

struct Row {
    ppid: u32,
    pgid: u32,
    uid: u32,
    name: String,
}

fn walk(table: &HashMap<u32, Row>, shell_pid: u32, fg_pgid: Option<i32>) -> Vec<ProcessInfo> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, row) in table {
        children.entry(row.ppid).or_default().push(*pid);
    }
    for kids in children.values_mut() {
        kids.sort_unstable();
    }

    let mut out = Vec::new();
    let mut stack = vec![(shell_pid, 0u8)];
    while let Some((pid, depth)) = stack.pop() {
        let Some(row) = table.get(&pid) else { continue };
        if out.len() >= MAX_TREE {
            break;
        }
        out.push(ProcessInfo {
            pid: Some(pid),
            name: Some(row.name.clone()),
            depth: depth as u32,
            foreground: fg_pgid.is_some_and(|g| g as u32 == row.pgid),
            ..Default::default()
        });
        if depth + 1 > MAX_DEPTH {
            continue;
        }
        if let Some(kids) = children.get(&pid) {
            for kid in kids.iter().rev() {
                stack.push((*kid, depth + 1));
            }
        }
    }
    out
}

#[cfg(windows)]
pub(super) fn terminate_descendants(root: u32) -> std::io::Result<()> {
    use std::collections::HashSet;
    let system = System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing().without_tasks()),
    )
    .map_err(std::io::Error::other)?;
    let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
    for (pid, process) in system.processes() {
        if let Some(parent) = process.parent() {
            children.entry(parent).or_default().push(*pid);
        }
    }
    let root = Pid::from_u32(root);
    let mut order = vec![root];
    let mut seen = HashSet::from([root]);
    let mut index = 0;
    while index < order.len() {
        if let Some(kids) = children.remove(&order[index]) {
            order.extend(kids.into_iter().filter(|pid| seen.insert(*pid)));
        }
        index += 1;
    }
    for pid in order.into_iter().skip(1).rev() {
        system.processes()[&pid].kill();
    }
    Ok(())
}

/// What an agent hook's report is checked against before it is applied to a
/// pane: the pane id it names comes from the environment, which a detached
/// `tmux` server or a shell reached some other way carries into places that
/// are not that pane any more.
pub fn descends_from(pid: u32, ancestor: u32) -> bool {
    let kind = ProcessRefreshKind::nothing().without_tasks();
    let Ok(system) = System::new_with_specifics(RefreshKind::nothing().with_processes(kind)) else {
        return false;
    };
    runs_under(pid, ancestor, |pid| {
        system
            .process(Pid::from_u32(pid))?
            .parent()
            .map(|p| p.as_u32())
    })
}

/// How far up a chain [`descends_from`] climbs before giving up. A hook sits a
/// handful of levels under the pane's shell: shell, agent, the agent's
/// `sh -c`, the hook.
const MAX_ANCESTRY: usize = 64;

fn runs_under(pid: u32, ancestor: u32, parent_of: impl Fn(u32) -> Option<u32>) -> bool {
    let mut cur = pid;
    for _ in 0..MAX_ANCESTRY {
        if cur == ancestor {
            return true;
        }
        match parent_of(cur) {
            Some(parent) if parent > 1 && parent != cur => cur = parent,
            _ => return false,
        }
    }
    false
}

fn listening_ports(procs: &[ProcessInfo]) -> (Vec<ListeningPort>, PortScan) {
    let owners: HashMap<_, _> = procs
        .iter()
        .map(|process| (process.pid.unwrap(), process.name.as_deref().unwrap()))
        .collect();
    let sockets = match listeners::get_all() {
        Ok(sockets) => sockets,
        Err(error) => {
            return (
                Vec::new(),
                PortScan::Unavailable(port_scan_status::Unavailable {
                    reason: Some(error.to_string()),
                }),
            );
        }
    };
    let mut ports = Vec::new();
    for socket in sockets {
        if socket.protocol != listeners::Protocol::TCP
            || socket.state != listeners::SocketState::Listen
        {
            continue;
        }
        if let Some(name) = owners.get(&socket.process.pid) {
            let address = match socket.socket.ip() {
                std::net::IpAddr::V4(ip) if ip.is_unspecified() => "*".to_owned(),
                std::net::IpAddr::V6(ip) => format!("[{ip}]"),
                ip => ip.to_string(),
            };
            record_listener(
                &mut ports,
                name,
                socket.socket.port(),
                socket.process.pid,
                address,
            );
        }
    }
    ports.sort_by_key(|entry| (entry.port, entry.pid));
    (ports, PortScan::Complete(Default::default()))
}

fn reaches_loopback(addr: &str) -> bool {
    matches!(
        addr,
        "" | "*" | "0.0.0.0" | "::" | "[::]" | "127.0.0.1" | "::1" | "[::1]" | "localhost"
    )
}

fn record_listener(ports: &mut Vec<ListeningPort>, name: &str, port: u16, pid: u32, addr: String) {
    if let Some(seen) = ports
        .iter_mut()
        .find(|e| e.port == Some(port as u32) && e.pid == Some(pid))
    {
        if !reaches_loopback(seen.addr.as_deref().unwrap()) && reaches_loopback(&addr) {
            seen.addr = Some(addr);
        }
        return;
    }
    ports.push(ListeningPort {
        port: Some(port as u32),
        pid: Some(pid),
        addr: Some(addr),
        name: Some(name.to_owned()),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_runs_under_its_ancestors_only() {
        // 1 ─ 10 (pane shell) ─ 20 (agent) ─ 30 (hook); 1 ─ 40 (tmux server) ─ 50
        let parent_of = |pid: u32| match pid {
            10 | 40 => Some(1),
            20 => Some(10),
            30 => Some(20),
            50 => Some(40),
            _ => None,
        };
        assert!(runs_under(30, 10, parent_of));
        assert!(runs_under(10, 10, parent_of));
        assert!(
            !runs_under(50, 10, parent_of),
            "a detached server is not the pane's"
        );
        assert!(
            !runs_under(10, 30, parent_of),
            "a parent is not under its child"
        );
        assert!(
            !runs_under(99, 10, parent_of),
            "a pid nobody knows is under nothing"
        );
        assert!(!runs_under(7, 10, |_| Some(7)), "a loop ends");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn this_process_descends_from_its_parent() {
        let me = std::process::id();
        let parent = unsafe { libc::getppid() } as u32;
        assert!(descends_from(me, me));
        if parent > 1 {
            assert!(descends_from(me, parent));
            assert!(!descends_from(parent, me));
        }
    }

    /// The uid every fabricated row belongs to unless a test says otherwise.
    const ME: u32 = 501;

    fn row(ppid: u32, name: &str) -> Row {
        Row {
            ppid,
            pgid: 0,
            uid: ME,
            name: name.to_string(),
        }
    }

    #[test]
    fn walk_is_depth_first_from_the_shell() {
        let table: HashMap<u32, Row> = [
            (100, row(1, "zsh")),
            (200, row(100, "make")),
            (300, row(200, "cc")),
            (400, row(100, "vim")),
            (500, row(1, "Finder")),
        ]
        .into_iter()
        .collect();

        let got = walk(&table, 100, None);
        let names: Vec<_> = got
            .iter()
            .map(|p| (p.name.as_deref().unwrap(), p.depth))
            .collect();
        assert_eq!(
            names,
            vec![("zsh", 0), ("make", 1), ("cc", 2), ("vim", 1)],
            "depth-first, ascending pid, shell's tree only"
        );
    }

    #[test]
    fn walk_marks_the_foreground_process_group() {
        let mut table: HashMap<u32, Row> = [(100, row(1, "zsh")), (200, row(100, "vim"))]
            .into_iter()
            .collect();
        table.get_mut(&100).unwrap().pgid = 100;
        table.get_mut(&200).unwrap().pgid = 200;

        let got = walk(&table, 100, Some(200));
        assert!(
            !got[0].foreground,
            "the shell is backgrounded while vim runs"
        );
        assert!(got[1].foreground, "vim's group owns the terminal");
    }

    #[test]
    fn walk_survives_a_cycle_in_the_table() {
        let table: HashMap<u32, Row> = [(100, row(200, "a")), (200, row(100, "b"))]
            .into_iter()
            .collect();
        let got = walk(&table, 100, None);
        assert!(got.len() <= MAX_TREE, "bounded, not infinite");
    }

    /// #731. The walk is depth-first over children in ascending pid order, so
    /// a shell whose earlier children brought a crowd used to exhaust the row
    /// budget before the traversal reached the newest child — and the newest
    /// child, highest pid and visited last, is precisely the `go run` someone
    /// started ten seconds ago and is looking for the port of.
    #[test]
    fn the_newest_child_survives_a_shell_crowded_with_older_ones() {
        let mut table: HashMap<u32, Row> = [(100, row(1, "zsh"))].into_iter().collect();
        // 80 older children, each with a child of its own: 160 processes, well
        // past the 64 the panel draws.
        for i in 0..80u32 {
            table.insert(200 + i * 2, row(100, "node"));
            table.insert(201 + i * 2, row(200 + i * 2, "esbuild"));
        }
        table.insert(9000, row(100, "go"));
        table.insert(9001, row(9000, "main"));

        let walked = walk(&table, 100, None);
        assert!(
            walked
                .iter()
                .any(|p| p.pid == Some(9001) && p.name.as_deref() == Some("main")),
            "the process holding the listener must reach the probe, got {} rows",
            walked.len()
        );

        let ports = vec![ListeningPort {
            port: Some(8080),
            pid: Some(9001),
            addr: Some("*".into()),
            name: Some("main".into()),
        }];
        let out = finish(walked, ports, PortScan::Complete(Default::default()));
        assert_eq!(
            out.processes.len(),
            MAX_PROCS,
            "the panel still gets a short list"
        );
        assert_eq!(
            out.ports.first().map(|p| p.port.unwrap()),
            Some(8080),
            "and the port survives the trim that dropped its owner's row"
        );
    }

    #[test]
    fn a_pathological_tree_still_stops() {
        let mut table: HashMap<u32, Row> = [(100, row(1, "zsh"))].into_iter().collect();
        for pid in 200..2000u32 {
            table.insert(pid, row(100, "fork-bomb"));
        }
        assert_eq!(walk(&table, 100, None).len(), MAX_TREE);
    }

    #[test]
    fn a_standing_probe_failure_is_logged_once_a_minute_not_once_a_poll() {
        let mut last = None;
        let t0 = std::time::Instant::now();
        let gap = std::time::Duration::from_secs(60);
        let line = "shell 100: listening-port probe failed";
        assert!(
            probe_log_due(&mut last, line, t0, gap),
            "the first one talks"
        );
        for poll in 1..30u64 {
            let now = t0 + std::time::Duration::from_secs(poll * 2);
            assert!(
                !probe_log_due(&mut last, line, now, gap),
                "the same reason again at +{}s",
                poll * 2
            );
        }
        assert!(
            probe_log_due(&mut last, "shell 100: permission denied", t0, gap),
            "a different reason is news even in the same breath"
        );
        assert!(
            probe_log_due(&mut last, line, t0 + gap, gap),
            "and a failure that outlives the gap still leaves a trail"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    use super::*;

    /// A dual-stack server shows up twice in the kernel's tables, once per
    /// family, and is one row in the panel — the reachable one.
    #[test]
    fn a_dual_stack_listener_collapses_to_its_reachable_address() {
        let mut ports = Vec::new();
        record_listener(&mut ports, "node.exe", 3000, 42, "192.168.1.5".into());
        record_listener(&mut ports, "node.exe", 3000, 42, "*".into());
        assert_eq!(ports.len(), 1, "one port, not one per address family");
        assert_eq!(
            ports[0].addr.as_deref().unwrap(),
            "*",
            "the loopback-reachable bind wins"
        );

        // ...and never the other way round: a wildcard already recorded is not
        // downgraded to an interface nobody can reach on localhost.
        let mut ports = Vec::new();
        record_listener(&mut ports, "node.exe", 3000, 42, "[::]".into());
        record_listener(&mut ports, "node.exe", 3000, 42, "192.168.1.5".into());
        assert_eq!(ports[0].addr.as_deref().unwrap(), "[::]");

        // Two processes on the same port number are two rows.
        record_listener(&mut ports, "python.exe", 3000, 43, "127.0.0.1".into());
        assert_eq!(ports.len(), 2);
    }

    /// The whole feature, against the live kernel table: a real
    /// `cmd.exe -> powershell.exe` chain holding a real socket.
    ///
    /// The listener must have the right port and owner, and listeners outside
    /// the pane's process tree must be excluded from the system-wide results.
    #[test]
    fn listening_ports_finds_the_pane_tree_s_socket_and_only_its_tree_s() {
        // The out-of-tree listener. It belongs to the test process, which is
        // the parent of the chain and so is never inside the tree rooted at it.
        let outsider = TcpListener::bind("127.0.0.1:0").expect("bind an out-of-tree listener");
        let outside_port = outsider.local_addr().expect("read its port").port();

        let stamp = format!("tty7-ports-{}", std::process::id());
        let dir = std::env::temp_dir();
        let script = dir.join(format!("{stamp}.ps1"));
        let port_file = dir.join(format!("{stamp}.port"));
        let _ = std::fs::remove_file(&port_file);
        // The port comes back through a file rather than a pipe: PowerShell
        // buffers redirected stdout, and a test that waits on a flush that
        // never comes is a test that hangs.
        let mut f = std::fs::File::create(&script).expect("write the listener script");
        write!(
            f,
            "$l = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)\r\n\
             $l.Start()\r\n\
             [System.IO.File]::WriteAllText('{}', [string]$l.LocalEndpoint.Port)\r\n\
             while ($true) {{ Start-Sleep -Seconds 1 }}\r\n",
            port_file.display().to_string().replace('\'', "''")
        )
        .expect("write the listener script");
        drop(f);

        // `cmd.exe` in front of PowerShell is what makes this a *tree* and not
        // one child: the listener sits at depth 1, reached only by walking.
        let mut child = std::process::Command::new("cmd.exe")
            .args([
                "/c",
                "powershell",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn the cmd -> powershell chain");
        let root = child.id();

        let cleanup = |child: &mut std::process::Child| {
            let _ = terminate_descendants(child.id());
            let _ = child.kill();
            let _ = child.wait();
        };

        // PowerShell's startup is measured in seconds on a cold machine, and
        // `WriteAllText` can be observed mid-write, so parse until it parses.
        let deadline = Instant::now() + Duration::from_secs(60);
        let inside_port = loop {
            if let Some(port) = std::fs::read_to_string(&port_file).ok().and_then(|text| {
                text.trim()
                    .trim_start_matches('\u{feff}')
                    .parse::<u16>()
                    .ok()
            }) {
                break port;
            }
            if Instant::now() >= deadline {
                cleanup(&mut child);
                let _ = std::fs::remove_file(&script);
                panic!("the in-tree listener never reported its port");
            }
            std::thread::sleep(Duration::from_millis(100));
        };

        let got = snapshot(root, None);
        cleanup(&mut child);
        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_file(&port_file);
        drop(outsider);

        assert!(
            got.processes.iter().any(|p| p.depth > 0),
            "the chain must be walked past its root: {:?}",
            got.processes
        );
        assert!(
            matches!(
                got.port_scan.as_ref().unwrap().status,
                Some(PortScan::Complete(_))
            ),
            "a kernel that answered has nothing to apologise for: {:?}",
            got.port_scan
        );
        let found = got
            .ports
            .iter()
            .find(|e| e.port == Some(inside_port as u32))
            .unwrap_or_else(|| {
                panic!("port {inside_port} is missing from {:?}", got.ports);
            });
        assert_eq!(
            found.addr.as_deref().unwrap(),
            "127.0.0.1",
            "a loopback bind keeps its address"
        );
        assert!(
            got.processes.iter().any(|p| p.pid == found.pid),
            "the port's owner must be one of the pane's own processes"
        );
        assert!(
            found
                .name
                .as_deref()
                .unwrap()
                .eq_ignore_ascii_case("powershell.exe"),
            "the row names the process holding the socket, got {:?}",
            found.name
        );
        assert!(
            !got.ports
                .iter()
                .any(|e| e.port == Some(outside_port as u32)),
            "port {outside_port} is held outside the tree and must not be listed: {:?}",
            got.ports
        );
        assert!(
            got.ports.windows(2).all(|w| w[0].port <= w[1].port),
            "rows arrive ordered by port, as they do on unix"
        );
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(crate) fn parse_ssh_invocation(argv: &[String]) -> Option<tty7_proto::v1::RemoteSession> {
    let program = argv.first()?;
    let name = std::path::Path::new(program).file_name()?.to_string_lossy();
    if name != "ssh" {
        return None;
    }

    let mut target = None;
    let mut i = 1;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            i += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            target = Some(arg.clone());
            i += 1;
            break;
        }

        if arg == "-W" || arg == "-w" || arg == "-L" || arg == "-R" || arg == "-D" {
            return None;
        }
        if arg == "-N" || arg == "-f" {
            return None;
        }
        if arg.starts_with("--") {
            return None;
        }

        if arg.len() == 2 {
            let flag = arg.as_bytes()[1] as char;
            if option_takes_value(flag) {
                i += 1;
                if i >= argv.len() {
                    return None;
                }
            }
        }
        i += 1;
    }

    let target = target?;
    if i < argv.len() {
        return None;
    }

    Some(tty7_proto::v1::RemoteSession {
        kind: Some(tty7_proto::v1::RemoteKind::Ssh as i32),
        argv: argv.to_vec(),
        target: Some(target),
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn option_takes_value(flag: char) -> bool {
    matches!(
        flag,
        'B' | 'b'
            | 'c'
            | 'D'
            | 'E'
            | 'e'
            | 'F'
            | 'I'
            | 'i'
            | 'J'
            | 'L'
            | 'l'
            | 'm'
            | 'O'
            | 'o'
            | 'p'
            | 'Q'
            | 'R'
            | 'S'
            | 'W'
            | 'w'
    )
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn foreground_argv(pid: i32) -> Option<Vec<String>> {
    let pid = Pid::from_u32(pid.try_into().ok()?);
    let mut system = System::new().ok()?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_cmd(UpdateKind::Always),
    );
    let cmd = system.process(pid)?.cmd();
    (!cmd.is_empty()).then(|| {
        cmd.iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    })
}

#[cfg(test)]
mod remote_tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_basic_ssh_invocation() {
        let inv = parse_ssh_invocation(&argv(&["ssh", "user@dev"])).unwrap();
        assert_eq!(inv.target.as_deref().unwrap(), "user@dev");
    }

    #[test]
    fn skips_connection_options_before_target() {
        let inv = parse_ssh_invocation(&argv(&[
            "/usr/bin/ssh",
            "-F",
            "/tmp/config",
            "-p",
            "2222",
            "-Jjump",
            "dev",
        ]))
        .unwrap();
        assert_eq!(inv.target.as_deref().unwrap(), "dev");
    }

    #[test]
    fn rejects_remote_commands_and_existing_forward_modes() {
        assert!(parse_ssh_invocation(&argv(&["ssh", "dev", "htop"])).is_none());
        assert!(parse_ssh_invocation(&argv(&["ssh", "-N", "dev"])).is_none());
        assert!(parse_ssh_invocation(&argv(&["ssh", "-W", "host:22", "dev"])).is_none());
        assert!(parse_ssh_invocation(&argv(&["scp", "dev:/x", "."])).is_none());
    }
}
