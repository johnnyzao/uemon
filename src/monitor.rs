use crate::config::{load_history, save_history, AppConfig};
use crate::log_parser::LogTailer;
use crate::model::{
    format_duration, ActiveBuild, BuildOrigin, BuildPhase, HistoryEntry, MonitorSnapshot,
    QueuedItem,
};
use crate::queue::read_bulk_queue;
use chrono::Local;
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
    TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct ProcInfo {
    ppid: u32,
    name_lower: String,
}

pub fn spawn_monitor(config: AppConfig, shared: Arc<Mutex<MonitorSnapshot>>) {
    thread::spawn(move || {
        let log_path = config
            .ubt_log_paths
            .first()
            .cloned()
            .unwrap_or_else(|| PathBuf::from(r"UnrealBuildTool\Log.txt"));
        let mut tailer = LogTailer::new(log_path);

        let mut history = load_history();
        let mut cmd_cache: HashMap<u32, String> = HashMap::new();
        let mut tracked_pid: Option<u32> = None;
        let mut build_started_at: Option<Instant> = None;
        let mut last_active_snapshot: Option<ActiveBuild> = None;

        loop {
            let procs = snapshot_processes();
            let app_ram_mb = current_process_ram_mb();

            // Prune dead PIDs from command-line cache
            cmd_cache.retain(|pid, _| procs.contains_key(pid));

            let mut ubt_pids: Vec<(u32, String)> = Vec::new();
            let mut uat_pids: Vec<(u32, String)> = Vec::new();
            let mut dotnet_pids: Vec<u32> = Vec::new();
            let mut uht_running = false;
            let mut cpp_workers: u32 = 0;
            let mut link_workers: u32 = 0;
            let mut shader_workers: u32 = 0;
            let mut first_cpp_pid: Option<u32> = None;
            let mut first_shader_pid: Option<u32> = None;

            for (&pid, info) in &procs {
                match info.name_lower.as_str() {
                    "unrealbuildtool.exe" => ubt_pids.push((pid, info.name_lower.clone())),
                    "automationtool.exe" | "unrealpak.exe" => {
                        uat_pids.push((pid, info.name_lower.clone()));
                    }
                    "dotnet.exe" => dotnet_pids.push(pid),
                    "unrealheadertool.exe" => {
                        uht_running = true;
                        if first_cpp_pid.is_none() {
                            first_cpp_pid = Some(pid);
                        }
                    }
                    "cl.exe" | "clang-cl.exe" => {
                        cpp_workers += 1;
                        if first_cpp_pid.is_none() {
                            first_cpp_pid = Some(pid);
                        }
                    }
                    "link.exe" | "lld-link.exe" => {
                        link_workers += 1;
                        if first_cpp_pid.is_none() {
                            first_cpp_pid = Some(pid);
                        }
                    }
                    "shadercompileworker.exe" => {
                        shader_workers += 1;
                        if first_shader_pid.is_none() {
                            first_shader_pid = Some(pid);
                        }
                    }
                    _ => {}
                }
            }

            // UE 5.x runs UnrealBuildTool.dll / AutomationTool.dll via dotnet.exe
            for pid in &dotnet_pids {
                let cmd = get_cached_cmdline(*pid, &mut cmd_cache);
                let lower = cmd.to_ascii_lowercase();
                if lower.contains("unrealbuildtool") {
                    ubt_pids.push((*pid, "UnrealBuildTool.dll".to_string()));
                } else if lower.contains("automationtool") {
                    uat_pids.push((*pid, "AutomationTool.dll".to_string()));
                }
            }

            // Bulletproof fallback: if cl.exe / link.exe / UHT are actively running
            // (e.g. Live Coding or dotnet UBT whose cmdline hasn't resolved yet),
            // promote their parent dotnet/LiveCoding process or cl.exe directly!
            if ubt_pids.is_empty() && (cpp_workers > 0 || link_workers > 0 || uht_running) {
                if let Some(cpp_pid) = first_cpp_pid {
                    let owner_pid = find_build_parent(&procs, cpp_pid).unwrap_or(cpp_pid);
                    ubt_pids.push((owner_pid, "C++ Compiler".to_string()));
                }
            }

            ubt_pids.sort_by_key(|(pid, _)| *pid);
            uat_pids.sort_by_key(|(pid, _)| *pid);

            let mut ubt_procs: Vec<(u32, String, String, BuildOrigin)> = Vec::new();
            for (pid, name) in &ubt_pids {
                let cmd = get_cached_cmdline(*pid, &mut cmd_cache);
                let origin = detect_origin(&procs, *pid, &mut cmd_cache);
                ubt_procs.push((*pid, name.clone(), cmd, origin));
            }

            let mut uat_procs: Vec<(u32, String, String, BuildOrigin)> = Vec::new();
            for (pid, name) in &uat_pids {
                let cmd = get_cached_cmdline(*pid, &mut cmd_cache);
                let origin = detect_origin(&procs, *pid, &mut cmd_cache);
                uat_procs.push((*pid, name.clone(), cmd, origin));
            }

            let shader_parent_origin = first_shader_pid
                .map(|pid| detect_origin(&procs, pid, &mut cmd_cache))
                .unwrap_or(BuildOrigin::UnrealEditor);

            // Collect unique project roots to inspect bulk.sqlite
            let mut roots: Vec<PathBuf> = config.watch_projects.clone();
            let mut seen_roots: HashSet<PathBuf> = roots.iter().cloned().collect();
            for (_, _, cmd, _) in ubt_procs.iter().chain(uat_procs.iter()) {
                if let Some(root) = extract_project_root(cmd) {
                    if seen_roots.insert(root.clone()) {
                        roots.push(root);
                    }
                }
            }

            let mut bulk_active_task: Option<String> = None;
            let mut queue_items: Vec<QueuedItem> = Vec::new();
            for root in &roots {
                if let Some(bulk) = read_bulk_queue(root) {
                    if bulk_active_task.is_none() {
                        bulk_active_task = bulk.active_task;
                    }
                    queue_items.extend(bulk.queued);
                }
            }

            let mut active: Option<ActiveBuild> = None;

            if let Some((pid, _, cmd, origin)) = ubt_procs.first() {
                if let Some(cmd_log) = extract_log_path(cmd).or_else(|| find_recent_build_log(&roots)) {
                    tailer.set_path(cmd_log);
                }
                if tracked_pid != Some(*pid) {
                    tracked_pid = Some(*pid);
                    build_started_at = Some(Instant::now());
                    tailer.reset_for_new_build();
                }

                let target = extract_target(cmd);
                let worktree = extract_worktree(cmd);
                let session_name = bulk_active_task
                    .clone()
                    .unwrap_or_else(|| format!("Sessão {} · {}", origin.label(), worktree));

                tailer.poll(*origin, &session_name);

                let phase = if uht_running {
                    BuildPhase::Uht
                } else if link_workers > 0 {
                    BuildPhase::Linking
                } else if cpp_workers > 0 {
                    BuildPhase::CppCompile
                } else {
                    tailer.phase_hint.unwrap_or(BuildPhase::CppCompile)
                };

                let (worker_count, worker_label) = if link_workers > 0 {
                    (link_workers, format!("{}× link.exe", link_workers))
                } else if cpp_workers > 0 {
                    (cpp_workers, format!("{}× cl.exe", cpp_workers))
                } else if uht_running {
                    (1, "UnrealHeaderTool".to_string())
                } else {
                    (1, "UnrealBuildTool".to_string())
                };

                let elapsed_secs = build_started_at
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0);

                let current_file = if !tailer.current_file.is_empty() {
                    tailer.current_file.clone()
                } else {
                    phase.label().to_string()
                };

                active = Some(ActiveBuild {
                    pid: *pid,
                    origin: *origin,
                    session_name,
                    worktree,
                    target,
                    phase,
                    stages: ["UHT", "C++", "Link", "Fim"],
                    step: tailer.step,
                    total: tailer.total,
                    elapsed_secs,
                    worker_count,
                    worker_label,
                    current_file,
                });

                for (q_pid, _, q_cmd, q_origin) in ubt_procs.iter().skip(1) {
                    let wt = extract_worktree(q_cmd);
                    queue_items.insert(
                        0,
                        QueuedItem {
                            origin: *q_origin,
                            session_name: format!("UBT PID {} ({})", q_pid, q_origin.label()),
                            target: extract_target(q_cmd),
                            worktree: wt,
                            reason: "Aguarda mutex UBT".to_string(),
                        },
                    );
                }

                if shader_workers > 0 {
                    queue_items.insert(
                        0,
                        QueuedItem {
                            origin: shader_parent_origin,
                            session_name: "Compilação de Shaders".to_string(),
                            target: format!("{}× ShaderCompileWorker", shader_workers),
                            worktree: "UnrealEditor".to_string(),
                            reason: "Em paralelo".to_string(),
                        },
                    );
                }
            } else if let Some((pid, name, cmd, origin)) = uat_procs.first() {
                if tracked_pid != Some(*pid) {
                    tracked_pid = Some(*pid);
                    build_started_at = Some(Instant::now());
                }
                let elapsed_secs = build_started_at
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0);
                let worktree = extract_worktree(cmd);
                let session_name = bulk_active_task
                    .clone()
                    .unwrap_or_else(|| format!("{} · {}", origin.label(), worktree));

                active = Some(ActiveBuild {
                    pid: *pid,
                    origin: *origin,
                    session_name,
                    worktree,
                    target: format!("UAT · {}", name),
                    phase: BuildPhase::Packaging,
                    stages: ["Prep", "Cook", "Pak", "Fim"],
                    step: 0,
                    total: 0,
                    elapsed_secs,
                    worker_count: (cpp_workers + shader_workers).max(1),
                    worker_label: name.clone(),
                    current_file: "A processar Cook / Package...".to_string(),
                });
            } else if shader_workers > 0 {
                if tracked_pid != Some(u32::MAX) {
                    tracked_pid = Some(u32::MAX);
                    build_started_at = Some(Instant::now());
                }
                let elapsed_secs = build_started_at
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0);

                active = Some(ActiveBuild {
                    pid: 0,
                    origin: shader_parent_origin,
                    session_name: "Compilação de Shaders".to_string(),
                    worktree: "UnrealEditor".to_string(),
                    target: "Global + Material Shaders".to_string(),
                    phase: BuildPhase::Shaders,
                    stages: ["Queue", "Shaders", "Cache", "Fim"],
                    step: 0,
                    total: 0,
                    elapsed_secs,
                    worker_count: shader_workers,
                    worker_label: format!("{}× ShaderCompileWorker", shader_workers),
                    current_file: format!("{} workers a compilar shaders...", shader_workers),
                });
            } else if let Some(prev) = last_active_snapshot.take() {
                tailer.poll(prev.origin, &prev.session_name);
                let succeeded = tailer
                    .finished_ok
                    .unwrap_or_else(|| tailer.errors.is_empty());
                let err_count = tailer.errors.len();
                let summary = if succeeded {
                    if prev.total > 0 {
                        format!("{} ações OK", prev.total)
                    } else {
                        "Concluído".to_string()
                    }
                } else if err_count > 0 {
                    format!("{} erro(s)", err_count)
                } else {
                    "Falhou".to_string()
                };

                let entry = HistoryEntry {
                    timestamp: Local::now(),
                    succeeded,
                    origin: prev.origin,
                    session_name: prev.session_name.clone(),
                    target: prev.target.clone(),
                    duration_secs: prev.elapsed_secs,
                    summary: summary.clone(),
                    error_count: err_count,
                };
                history.insert(0, entry);
                if history.len() > 40 {
                    history.truncate(40);
                }
                save_history(&history);

                if config.show_toasts {
                    send_toast(&prev, succeeded, &summary);
                }

                tracked_pid = None;
                build_started_at = None;
            }

            if active.is_some() {
                last_active_snapshot = active.clone();
            }

            let watching_summary = if roots.is_empty() {
                "A vigiar UBT · UAT · Shaders".to_string()
            } else {
                format!("A vigiar UBT · Shaders · {} projeto(s)", roots.len())
            };

            if let Ok(mut guard) = shared.lock() {
                guard.active = active;
                guard.queue = queue_items;
                guard.errors = tailer.errors.clone();
                guard.history = history.clone();
                guard.app_ram_mb = app_ram_mb;
                guard.app_cpu_pct = 0.0;
                guard.watching_summary = watching_summary;
                guard.active_log_path = Some(tailer.current_path().to_string_lossy().to_string());
            }

            thread::sleep(Duration::from_millis(config.poll_interval_ms.max(400)));
        }
    });
}

fn snapshot_processes() -> HashMap<u32, ProcInfo> {
    let mut map = HashMap::with_capacity(256);
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return map;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name_lower = String::from_utf16_lossy(&entry.szExeFile[..len])
                    .to_ascii_lowercase();
                map.insert(
                    entry.th32ProcessID,
                    ProcInfo {
                        ppid: entry.th32ParentProcessID,
                        name_lower,
                    },
                );
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    map
}

fn current_process_ram_mb() -> f32 {
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
            return pmc.WorkingSetSize as f32 / (1024.0 * 1024.0);
        }
    }
    0.0
}

fn get_cached_cmdline(pid: u32, cache: &mut HashMap<u32, String>) -> String {
    if let Some(existing) = cache.get(&pid) {
        return existing.clone();
    }
    let query = format!(
        "(Get-CimInstance Win32_Process -Filter 'ProcessId={}').CommandLine",
        pid
    );
    let ps_path = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
    let out = Command::new(ps_path)
        .args(["-NoProfile", "-NonInteractive", "-Command", &query])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if !out.is_empty() {
        cache.insert(pid, out.clone());
    }
    out
}

fn find_build_parent(procs: &HashMap<u32, ProcInfo>, start_pid: u32) -> Option<u32> {
    let mut current = start_pid;
    for _ in 0..6 {
        let info = procs.get(&current)?;
        if info.name_lower == "dotnet.exe"
            || info.name_lower == "unrealbuildtool.exe"
            || info.name_lower == "livecodingconsole.exe"
        {
            return Some(current);
        }
        if info.ppid == 0 || info.ppid == current {
            break;
        }
        current = info.ppid;
    }
    None
}

fn find_recent_build_log(roots: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for root in roots {
        let dir = root.join("Intermediate").join("BuildQueue");
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("log") {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if let Ok(age) = modified.elapsed() {
                        if age.as_secs() <= 180 {
                            if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                                best = Some((modified, p));
                            }
                        }
                    }
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

fn detect_origin(
    procs: &HashMap<u32, ProcInfo>,
    start_pid: u32,
    cmd_cache: &mut HashMap<u32, String>,
) -> BuildOrigin {
    let mut current = start_pid;
    for _ in 0..10 {
        let Some(info) = procs.get(&current) else {
            break;
        };
        let name = info.name_lower.as_str();
        if name.contains("codex") {
            return BuildOrigin::Codex;
        }
        if name.contains("antigravity") {
            return BuildOrigin::Antigravity;
        }
        if name.contains("claude") {
            return BuildOrigin::Claude;
        }
        if name == "devenv.exe" || name == "msbuild.exe" {
            return BuildOrigin::VisualStudio;
        }
        if name.contains("rider") {
            return BuildOrigin::Rider;
        }
        if name.contains("unrealeditor") || name.contains("livecodingconsole") {
            return BuildOrigin::UnrealEditor;
        }
        if name == "node.exe" {
            let cmd = get_cached_cmdline(current, cmd_cache).to_ascii_lowercase();
            if cmd.contains("codex") {
                return BuildOrigin::Codex;
            }
            if cmd.contains("claude") {
                return BuildOrigin::Claude;
            }
            if cmd.contains("antigravity") {
                return BuildOrigin::Antigravity;
            }
        }
        if name == "windowsterminal.exe" || name == "wt.exe" {
            return BuildOrigin::Terminal;
        }
        if info.ppid == 0 || info.ppid == current {
            break;
        }
        current = info.ppid;
    }
    BuildOrigin::Terminal
}

fn extract_target(cmd: &str) -> String {
    let mut parts = Vec::new();
    for token in cmd.split_whitespace() {
        let clean = token.trim_matches('"');
        if clean.ends_with("Editor")
            || clean.ends_with("Game")
            || clean.ends_with("Server")
            || clean == "Win64"
            || clean == "Development"
            || clean == "DebugGame"
            || clean == "Shipping"
        {
            if !parts.contains(&clean.to_string()) {
                parts.push(clean.to_string());
            }
        }
    }
    if parts.is_empty() {
        "Unreal Engine Target".to_string()
    } else {
        parts.join(" · ")
    }
}

fn extract_project_root(cmd: &str) -> Option<PathBuf> {
    for token in cmd.split_whitespace() {
        let clean = token.trim_matches('"');
        let lower = clean.to_ascii_lowercase();
        if let Some(idx) = lower.find(".uproject") {
            let path_part = &clean[..idx + ".uproject".len()];
            let path_part = path_part
                .trim_start_matches("-Project=")
                .trim_start_matches("-project=");
            let p = PathBuf::from(path_part.trim_matches('"'));
            if let Some(parent) = p.parent() {
                if parent.exists() {
                    return Some(parent.to_path_buf());
                }
            }
        }
    }
    None
}

fn extract_log_path(cmd: &str) -> Option<PathBuf> {
    for token in cmd.split_whitespace() {
        let clean = token.trim_matches('"');
        if let Some(rest) = clean
            .strip_prefix("-Log=")
            .or_else(|| clean.strip_prefix("-log="))
        {
            let p = PathBuf::from(rest.trim_matches('"'));
            return Some(p);
        }
    }
    None
}

fn extract_worktree(cmd: &str) -> String {
    if let Some(root) = extract_project_root(cmd) {
        // Distinguish Shadyport\output\copies\2 as "copies/2"
        let lossy = root.to_string_lossy();
        if let Some(idx) = lossy.to_ascii_lowercase().find(r"\copies\") {
            return lossy[idx + 1..].replace('\\', "/");
        }
        if let Some(name) = root.file_name() {
            return name.to_string_lossy().to_string();
        }
    }
    "Unreal".to_string()
}

fn send_toast(build: &ActiveBuild, succeeded: bool, summary: &str) {
    let title = if succeeded {
        format!("Build concluído · {}", build.origin.label())
    } else {
        format!("Build falhou · {}", build.origin.label())
    };
    let body = format!(
        "{} ({}) — {}",
        build.session_name,
        format_duration(build.elapsed_secs),
        summary
    );
    let _ = winrt_notification::Toast::new(winrt_notification::Toast::POWERSHELL_APP_ID)
        .title(&title)
        .text1(&body)
        .show();
}
