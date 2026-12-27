use crate::config::{kill_build_process, load_history, save_history, AppConfig};
use crate::log_parser::LogTailer;
use crate::model::{
    format_duration, ActiveBuild, BuildOrigin, BuildPhase, HistoryEntry, MonitorSnapshot,
    QueuedItem, TrippedCircuit,
};
use crate::queue::read_bulk_queue;
use chrono::Local;
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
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

pub struct MonitorControls {
    pub clear_history: Arc<AtomicBool>,
    pub fail_fast: Arc<AtomicBool>,
    pub circuit_breaker: Arc<AtomicBool>,
    pub reset_circuit: Arc<AtomicBool>,
}

struct CircuitEntry {
    info: TrippedCircuit,
    tripped_at: SystemTime,
    error_file_path: Option<PathBuf>,
}

pub fn spawn_monitor(
    config: AppConfig,
    shared: Arc<Mutex<MonitorSnapshot>>,
    controls: MonitorControls,
) {
    thread::spawn(move || {
        let default_log = config
            .ubt_log_paths
            .first()
            .cloned()
            .unwrap_or_else(|| PathBuf::from(r"UnrealBuildTool\Log.txt"));
        let mut tailers: HashMap<u32, LogTailer> = HashMap::new();
        let mut start_times: HashMap<u32, Instant> = HashMap::new();
        let mut first_error_at: HashMap<u32, Instant> = HashMap::new();
        let mut killed_pids: HashSet<u32> = HashSet::new();
        let mut circuit: Option<CircuitEntry> = None;

        let mut history = load_history();
        let mut cmd_cache: HashMap<u32, String> = HashMap::new();
        let mut last_active_map: HashMap<u32, ActiveBuild> = HashMap::new();

        loop {
            if controls.clear_history.swap(false, Ordering::SeqCst) {
                history.clear();
            }
            if controls.reset_circuit.swap(false, Ordering::SeqCst) {
                circuit = None;
            }

            // Auto-reset circuit if the broken source file was saved after the failure
            if let Some(ref c) = circuit {
                if let Some(ref path) = c.error_file_path {
                    if let Ok(meta) = std::fs::metadata(path) {
                        if let Ok(modified) = meta.modified() {
                            if modified > c.tripped_at {
                                circuit = None;
                            }
                        }
                    }
                }
            }

            let fail_fast_on = controls.fail_fast.load(Ordering::Relaxed);
            let circuit_on = controls.circuit_breaker.load(Ordering::Relaxed);

            let procs = snapshot_processes();
            let app_ram_mb = current_process_ram_mb();

            // Prune dead PIDs from caches
            cmd_cache.retain(|pid, _| procs.contains_key(pid));
            killed_pids.retain(|pid| procs.contains_key(pid));
            first_error_at.retain(|pid, _| procs.contains_key(pid));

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

            // Bulletproof fallback if cl.exe / link.exe / UHT are running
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
            let mut editing_items: Vec<QueuedItem> = Vec::new();
            for root in &roots {
                if let Some(bulk) = read_bulk_queue(root) {
                    if bulk_active_task.is_none() {
                        bulk_active_task = bulk.active_task;
                    }
                    queue_items.extend(bulk.ready_queue);
                    editing_items.extend(bulk.editing_sessions);
                }
            }

            let mut active_builds: Vec<ActiveBuild> = Vec::new();
            let mut current_pids: HashSet<u32> = HashSet::new();
            let mut all_errors = Vec::new();

            // Build an ActiveBuild card for EVERY running UBT process (supports parallel builds!)
            for (idx, (pid, _, cmd, origin)) in ubt_procs.iter().enumerate() {
                current_pids.insert(*pid);
                let started = *start_times.entry(*pid).or_insert_with(Instant::now);

                let log_for_pid = extract_log_path(cmd)
                    .or_else(|| {
                        if idx == 0 {
                            find_recent_build_log(&roots)
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| default_log.clone());

                let tailer = tailers.entry(*pid).or_insert_with(|| {
                    let mut t = LogTailer::new(log_for_pid.clone());
                    t.reset_for_new_build();
                    t
                });
                tailer.set_path(log_for_pid.clone());

                let target = extract_target(cmd);
                let worktree = extract_worktree(cmd);
                let session_name = if idx == 0 {
                    bulk_active_task
                        .clone()
                        .unwrap_or_else(|| format!("Sessão {} · {}", origin.label(), worktree))
                } else {
                    format!("Build paralelo · {}", worktree)
                };

                tailer.poll(*origin, &session_name);
                all_errors.extend(tailer.errors.clone());

                // Circuit Breaker: if this worktree is already tripped and a brand-new build starts,
                // stop it immediately so queued builds don't waste minutes hitting the same error!
                if circuit_on && !killed_pids.contains(pid) {
                    if let Some(ref mut c) = circuit {
                        if c.info.worktree == worktree && started.elapsed().as_secs() <= 15 {
                            killed_pids.insert(*pid);
                            c.info.blocked_count += 1;
                            kill_build_process(*pid, false, ubt_procs.len() <= 1);
                            continue;
                        }
                    }
                }

                // Fail-Fast: if fatal compile errors already appeared in this build, wait 2s to
                // collect sibling errors, then stop the doomed build and trip the circuit!
                if fail_fast_on && !tailer.errors.is_empty() && !killed_pids.contains(pid) {
                    let first_err = *first_error_at.entry(*pid).or_insert_with(Instant::now);
                    if first_err.elapsed() >= Duration::from_secs(2) {
                        killed_pids.insert(*pid);
                        if let Some(e) = tailer.errors.first() {
                            circuit = Some(CircuitEntry {
                                info: TrippedCircuit {
                                    worktree: worktree.clone(),
                                    error_code: e.code.clone(),
                                    file_line: e.file_line.clone(),
                                    message: e.message.clone(),
                                    blocked_count: 0,
                                },
                                tripped_at: SystemTime::now(),
                                error_file_path: extract_file_from_file_line(&e.file_line),
                            });
                            if config.show_toasts {
                                send_fail_fast_toast(&worktree, &e.code, &e.file_line);
                            }
                        }
                        kill_build_process(*pid, false, ubt_procs.len() <= 1);
                    }
                }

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

                let current_file = if !tailer.current_file.is_empty() {
                    tailer.current_file.clone()
                } else {
                    phase.label().to_string()
                };

                active_builds.push(ActiveBuild {
                    pid: *pid,
                    origin: *origin,
                    session_name,
                    worktree,
                    target,
                    phase,
                    stages: ["UHT", "C++", "Link", "Fim"],
                    step: tailer.step,
                    total: tailer.total,
                    elapsed_secs: started.elapsed().as_secs(),
                    worker_count,
                    worker_label,
                    current_file,
                    log_path: Some(log_for_pid.to_string_lossy().to_string()),
                });
            }

            // UAT / Cook / Package builds
            for (pid, name, cmd, origin) in &uat_procs {
                current_pids.insert(*pid);
                let started = *start_times.entry(*pid).or_insert_with(Instant::now);
                let worktree = extract_worktree(cmd);
                let session_name = bulk_active_task
                    .clone()
                    .unwrap_or_else(|| format!("{} · {}", origin.label(), worktree));

                active_builds.push(ActiveBuild {
                    pid: *pid,
                    origin: *origin,
                    session_name,
                    worktree,
                    target: format!("UAT · {}", name),
                    phase: BuildPhase::Packaging,
                    stages: ["Prep", "Cook", "Pak", "Fim"],
                    step: 0,
                    total: 0,
                    elapsed_secs: started.elapsed().as_secs(),
                    worker_count: (cpp_workers + shader_workers).max(1),
                    worker_label: name.clone(),
                    current_file: "A processar Cook / Package...".to_string(),
                    log_path: extract_log_path(cmd).map(|p| p.to_string_lossy().to_string()),
                });
            }

            // Shader compilation (shown as its own active card if running)
            if shader_workers > 0 {
                let shader_pid = u32::MAX;
                current_pids.insert(shader_pid);
                let started = *start_times.entry(shader_pid).or_insert_with(Instant::now);

                active_builds.push(ActiveBuild {
                    pid: 0,
                    origin: shader_parent_origin,
                    session_name: "Compilação de Shaders".to_string(),
                    worktree: "UnrealEditor".to_string(),
                    target: "Global + Material Shaders".to_string(),
                    phase: BuildPhase::Shaders,
                    stages: ["Queue", "Shaders", "Cache", "Fim"],
                    step: 0,
                    total: 0,
                    elapsed_secs: started.elapsed().as_secs(),
                    worker_count: shader_workers,
                    worker_label: format!("{}× ShaderCompileWorker", shader_workers),
                    current_file: format!("{} workers a compilar shaders...", shader_workers),
                    log_path: None,
                });
            }

            // Detect finished builds -> record in History & send Toast
            let finished_pids: Vec<u32> = last_active_map
                .keys()
                .copied()
                .filter(|pid| !current_pids.contains(pid))
                .collect();

            for finished_pid in finished_pids {
                if let Some(prev) = last_active_map.remove(&finished_pid) {
                    let (succeeded, err_count, first_err_opt) =
                        if let Some(mut t) = tailers.remove(&finished_pid) {
                            t.poll(prev.origin, &prev.session_name);
                            let ok = t.finished_ok.unwrap_or_else(|| t.errors.is_empty());
                            (ok, t.errors.len(), t.errors.first().cloned())
                        } else {
                            (true, 0, None)
                        };
                    start_times.remove(&finished_pid);

                    // Trip circuit breaker if build failed with errors; clear it if a build succeeded!
                    if succeeded {
                        if circuit
                            .as_ref()
                            .map(|c| c.info.worktree == prev.worktree)
                            .unwrap_or(false)
                        {
                            circuit = None;
                        }
                    } else if let Some(e) = first_err_opt {
                        if circuit_on && circuit.is_none() {
                            circuit = Some(CircuitEntry {
                                info: TrippedCircuit {
                                    worktree: prev.worktree.clone(),
                                    error_code: e.code.clone(),
                                    file_line: e.file_line.clone(),
                                    message: e.message.clone(),
                                    blocked_count: 0,
                                },
                                tripped_at: SystemTime::now(),
                                error_file_path: extract_file_from_file_line(&e.file_line),
                            });
                        }
                    }

                    // Ignore tiny 1-second blips unless they had errors
                    if prev.elapsed_secs >= 2 || !succeeded {
                        let summary = if succeeded {
                            if prev.total > 0 {
                                format!("{} ações OK", prev.total)
                            } else {
                                "Concluído".to_string()
                            }
                        } else if err_count > 0 {
                            format!("{} erro(s)", err_count)
                        } else {
                            "Falhou / Parado".to_string()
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
                    }
                }
            }

            for b in &active_builds {
                let key = if b.phase == BuildPhase::Shaders {
                    u32::MAX
                } else {
                    b.pid
                };
                last_active_map.insert(key, b.clone());
            }

            let active_log_path = active_builds
                .first()
                .and_then(|b| b.log_path.clone())
                .or_else(|| find_recent_build_log(&roots).map(|p| p.to_string_lossy().to_string()))
                .or_else(|| Some(default_log.to_string_lossy().to_string()));

            let watching_summary = if roots.is_empty() {
                "A vigiar UBT · UAT · Shaders".to_string()
            } else {
                format!("A vigiar UBT · Shaders · {} projeto(s)", roots.len())
            };

            if let Ok(mut guard) = shared.lock() {
                guard.active_builds = active_builds;
                guard.queue = queue_items;
                guard.editing = editing_items;
                guard.errors = all_errors;
                guard.history = history.clone();
                guard.tripped_circuit = circuit.as_ref().map(|c| c.info.clone());
                guard.app_ram_mb = app_ram_mb;
                guard.watching_summary = watching_summary;
                guard.active_log_path = active_log_path;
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
                        if age.as_secs() <= 300 {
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
            return Some(PathBuf::from(rest.trim_matches('"')));
        }
    }
    None
}

fn extract_worktree(cmd: &str) -> String {
    if let Some(root) = extract_project_root(cmd) {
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

fn extract_file_from_file_line(file_line: &str) -> Option<PathBuf> {
    let idx = file_line.rfind(':')?;
    let path_str = &file_line[..idx];
    let p = PathBuf::from(path_str);
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

fn send_fail_fast_toast(worktree: &str, code: &str, file_line: &str) {
    let title = format!("Fail-Fast · {} parado ({})", worktree, code);
    spawn_windows_toast(&title, file_line);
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
    spawn_windows_toast(&title, &body);
}

fn spawn_windows_toast(title: &str, body: &str) {
    let safe_title = title.replace('\'', "''").replace('<', "").replace('>', "");
    let safe_body = body.replace('\'', "''").replace('<', "").replace('>', "");
    let script = format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null; \
         $xml = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
         $nodes = $xml.GetElementsByTagName('text'); \
         $nodes.Item(0).AppendChild($xml.CreateTextNode('{safe_title}')) | Out-Null; \
         $nodes.Item(1).AppendChild($xml.CreateTextNode('{safe_body}')) | Out-Null; \
         $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('UEMon').Show($toast)"
    );
    let ps_path = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
    let _ = Command::new(ps_path)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}
