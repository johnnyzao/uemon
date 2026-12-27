#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod log_parser;
mod model;
mod monitor;
mod queue;
mod tray;

use chrono::Local;
use config::{
    clear_history, is_autostart_enabled, kill_all_unreal_builds, kill_build_process, load_config,
    open_log_file, save_config, set_autostart, AppConfig,
};
use model::{
    ActiveBuild, BuildError, BuildOrigin, BuildPhase, HistoryEntry, MonitorSnapshot, QueuedItem,
    TrippedCircuit,
};
use monitor::MonitorControls;
use queue::remove_bulk_session;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon as WindowIcon, WindowBuilder};
use tray::{TrayAction, TrayController, TrayStatus};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
};
use wry::WebViewBuilder;

const UI_HTML: &str = include_str!("../assets/ui.html");

#[derive(Debug)]
enum UserEvent {
    Ipc(String),
}

#[derive(Debug, Deserialize)]
struct IpcMessage {
    cmd: String,
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    is_shaders: bool,
    #[serde(default)]
    log_path: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    project_root: Option<String>,
}

#[derive(Serialize)]
struct UiPayload {
    active_builds: Vec<UiActiveBuild>,
    queue: Vec<UiQueuedItem>,
    editing: Vec<UiQueuedItem>,
    errors: Vec<BuildError>,
    history: Vec<UiHistoryEntry>,
    tripped_circuit: Option<TrippedCircuit>,
    app_ram_mb: f32,
    watching_summary: String,
    pill_mode: bool,
    always_on_top: bool,
    demo_mode: bool,
    auto_pill: bool,
    autostart: bool,
    fail_fast: bool,
    circuit_breaker: bool,
}

#[derive(Serialize)]
struct UiActiveBuild {
    pid: u32,
    origin: BuildOrigin,
    session_name: String,
    worktree: String,
    target: String,
    phase: BuildPhase,
    phase_label: &'static str,
    stage_index: usize,
    stages: [&'static str; 4],
    step: u32,
    total: u32,
    elapsed_secs: u64,
    worker_count: u32,
    worker_label: String,
    current_file: String,
    log_path: Option<String>,
}

#[derive(Serialize)]
struct UiQueuedItem {
    session_id: String,
    project_root: String,
    origin: BuildOrigin,
    session_name: String,
    target: String,
    worktree: String,
    reason: String,
}

#[derive(Serialize)]
struct UiHistoryEntry {
    succeeded: bool,
    origin: BuildOrigin,
    session_name: String,
    target: String,
    duration_secs: u64,
    summary: String,
    time_label: String,
}

fn ensure_single_instance() -> bool {
    let title: Vec<u16> = "UEMon\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if !hwnd.is_null() {
            ShowWindow(hwnd, SW_SHOW);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
            return false;
        }
    }
    true
}

fn main() {
    if !ensure_single_instance() {
        return;
    }

    let mut demo_mode = std::env::args().any(|a| a == "--demo");
    let start_minimized = std::env::args().any(|a| a == "--minimized");
    let mut cfg: AppConfig = load_config();
    let mut autostart = is_autostart_enabled();
    let shared = Arc::new(Mutex::new(MonitorSnapshot::default()));
    let clear_history_flag = Arc::new(AtomicBool::new(false));
    let fail_fast_flag = Arc::new(AtomicBool::new(cfg.fail_fast));
    let circuit_breaker_flag = Arc::new(AtomicBool::new(cfg.circuit_breaker));
    let reset_circuit_flag = Arc::new(AtomicBool::new(false));

    monitor::spawn_monitor(
        cfg.clone(),
        Arc::clone(&shared),
        MonitorControls {
            clear_history: Arc::clone(&clear_history_flag),
            fail_fast: Arc::clone(&fail_fast_flag),
            circuit_breaker: Arc::clone(&circuit_breaker_flag),
            reset_circuit: Arc::clone(&reset_circuit_flag),
        },
    );

    let (icon_rgba, icon_w, icon_h) = load_app_icon();
    let window_icon = WindowIcon::from_rgba(icon_rgba.clone(), icon_w, icon_h).ok();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("UEMon")
        .with_inner_size(LogicalSize::new(420.0, 640.0))
        .with_min_inner_size(LogicalSize::new(56.0, 56.0))
        .with_decorations(false)
        .with_always_on_top(cfg.always_on_top)
        .with_visible(!start_minimized)
        .with_window_icon(window_icon)
        .build(&event_loop)
        .expect("Failed to create UEMon window");

    let webview = WebViewBuilder::new()
        .with_html(UI_HTML)
        .with_ipc_handler(move |req| {
            let _ = proxy.send_event(UserEvent::Ipc(req.body().to_string()));
        })
        .build(&window)
        .expect("Failed to create WebView2 instance");

    let mut tray = TrayController::new(&icon_rgba, icon_w, icon_h, cfg.auto_pill, autostart);

    let started_at = Instant::now();
    let mut visible = !start_minimized;
    let mut pill_mode = false;
    let mut always_on_top = cfg.always_on_top;
    let mut was_real_active = false;
    let mut auto_hide_at: Option<Instant> = None;
    let mut done_badge_until: Option<Instant> = None;
    let mut last_tooltip = String::new();
    let mut last_push = Instant::now() - Duration::from_secs(10);

    let fallback_log = cfg
        .ubt_log_paths
        .first()
        .cloned()
        .unwrap_or_else(|| PathBuf::from(r"UnrealBuildTool\Log.txt"));

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(250));

        match event {
            Event::NewEvents(StartCause::Init) => {}
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if tray.is_some() {
                    visible = false;
                    auto_hide_at = None;
                    window.set_visible(false);
                } else {
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::Ipc(raw)) => {
                if let Ok(msg) = serde_json::from_str::<IpcMessage>(&raw) {
                    match msg.cmd.as_str() {
                        "drag_window" => {
                            let _ = window.drag_window();
                        }
                        "minimize_window" => {
                            window.set_minimized(true);
                        }
                        "hide_to_tray" => {
                            if tray.is_some() {
                                visible = false;
                                auto_hide_at = None;
                                window.set_visible(false);
                            } else {
                                *control_flow = ControlFlow::Exit;
                            }
                        }
                        "toggle_pin" => {
                            always_on_top = !always_on_top;
                            cfg.always_on_top = always_on_top;
                            save_config(&cfg);
                            window.set_always_on_top(always_on_top);
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "toggle_demo" => {
                            demo_mode = !demo_mode;
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "toggle_pill" => {
                            auto_hide_at = None;
                            pill_mode = !pill_mode;
                            let size = if pill_mode {
                                LogicalSize::new(62.0, 62.0)
                            } else {
                                LogicalSize::new(420.0, 640.0)
                            };
                            window.set_inner_size(size);
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "toggle_auto_pill" => {
                            cfg.auto_pill = !cfg.auto_pill;
                            save_config(&cfg);
                            if let Some(ref t) = tray {
                                t.sync_checks(cfg.auto_pill, autostart);
                            }
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "toggle_autostart" => {
                            let target = !autostart;
                            if set_autostart(target) {
                                autostart = target;
                            }
                            if let Some(ref t) = tray {
                                t.sync_checks(cfg.auto_pill, autostart);
                            }
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "open_log" => {
                            let target_log = msg
                                .log_path
                                .filter(|s| !s.is_empty())
                                .map(PathBuf::from)
                                .or_else(|| {
                                    shared
                                        .lock()
                                        .ok()
                                        .and_then(|g| g.active_log_path.clone())
                                        .map(PathBuf::from)
                                })
                                .unwrap_or_else(|| fallback_log.clone());
                            open_log_file(&target_log);
                        }
                        "kill_build" => {
                            if !demo_mode {
                                let only_one_build = shared
                                    .lock()
                                    .map(|g| g.active_builds.len() <= 1)
                                    .unwrap_or(true);
                                kill_build_process(msg.pid, msg.is_shaders, only_one_build);
                            }
                        }
                        "kill_all" => {
                            if !demo_mode {
                                let pids: Vec<u32> = shared
                                    .lock()
                                    .map(|g| g.active_builds.iter().map(|b| b.pid).collect())
                                    .unwrap_or_default();
                                kill_all_unreal_builds(&pids);
                            }
                        }
                        "clear_history" => {
                            clear_history();
                            clear_history_flag.store(true, Ordering::SeqCst);
                            if let Ok(mut g) = shared.lock() {
                                g.history.clear();
                            }
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "toggle_fail_fast" => {
                            cfg.fail_fast = !cfg.fail_fast;
                            fail_fast_flag.store(cfg.fail_fast, Ordering::Relaxed);
                            save_config(&cfg);
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "toggle_circuit_breaker" => {
                            cfg.circuit_breaker = !cfg.circuit_breaker;
                            circuit_breaker_flag.store(cfg.circuit_breaker, Ordering::Relaxed);
                            if !cfg.circuit_breaker {
                                reset_circuit_flag.store(true, Ordering::SeqCst);
                            }
                            save_config(&cfg);
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "reset_circuit" => {
                            reset_circuit_flag.store(true, Ordering::SeqCst);
                            if let Ok(mut g) = shared.lock() {
                                g.tripped_circuit = None;
                            }
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "remove_session" => {
                            if let (Some(root), Some(sid)) = (msg.project_root, msg.session_id) {
                                if !root.is_empty() && !sid.is_empty() && !demo_mode {
                                    remove_bulk_session(&PathBuf::from(root), &sid);
                                }
                            }
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        "ready" => {
                            last_push = Instant::now() - Duration::from_secs(10);
                        }
                        _ => {}
                    }
                }
            }
            Event::MainEventsCleared => {
                if let Some(ref t) = tray {
                    if let Some(action) = t.poll_action() {
                        match action {
                            TrayAction::ToggleWindow => {
                                auto_hide_at = None;
                                if !visible || window.is_minimized() {
                                    visible = true;
                                    window.set_visible(true);
                                    window.set_minimized(false);
                                    window.set_focus();
                                    last_push = Instant::now() - Duration::from_secs(10);
                                } else {
                                    visible = false;
                                    window.set_visible(false);
                                }
                            }
                            TrayAction::TogglePill => {
                                auto_hide_at = None;
                                if !visible {
                                    visible = true;
                                    window.set_visible(true);
                                }
                                window.set_minimized(false);
                                pill_mode = !pill_mode;
                                let size = if pill_mode {
                                    LogicalSize::new(62.0, 62.0)
                                } else {
                                    LogicalSize::new(420.0, 640.0)
                                };
                                window.set_inner_size(size);
                                last_push = Instant::now() - Duration::from_secs(10);
                            }
                            TrayAction::ToggleAutoPill => {
                                cfg.auto_pill = !cfg.auto_pill;
                                save_config(&cfg);
                                t.sync_checks(cfg.auto_pill, autostart);
                                last_push = Instant::now() - Duration::from_secs(10);
                            }
                            TrayAction::ToggleAutostart => {
                                let target = !autostart;
                                if set_autostart(target) {
                                    autostart = target;
                                }
                                t.sync_checks(cfg.auto_pill, autostart);
                                last_push = Instant::now() - Duration::from_secs(10);
                            }
                            TrayAction::ToggleDemo => {
                                demo_mode = !demo_mode;
                                last_push = Instant::now() - Duration::from_secs(10);
                            }
                            TrayAction::Quit => {
                                *control_flow = ControlFlow::Exit;
                                return;
                            }
                        }
                    }
                }

                if last_push.elapsed() >= Duration::from_millis(500) {
                    last_push = Instant::now();
                    visible = window.is_visible();
                    let (snap, real_active) = build_snapshot(&shared, demo_mode, started_at);

                    // Auto-Pill lifecycle
                    if real_active && !was_real_active {
                        auto_hide_at = None;
                        done_badge_until = None;
                        if cfg.auto_pill && !visible {
                            visible = true;
                            pill_mode = true;
                            window.set_inner_size(LogicalSize::new(62.0, 62.0));
                            window.set_visible(true);
                        }
                    } else if !real_active && was_real_active {
                        done_badge_until = Some(Instant::now() + Duration::from_secs(15));
                        if cfg.auto_pill && visible && pill_mode {
                            let secs = if snap.errors.is_empty() { 6 } else { 10 };
                            auto_hide_at = Some(Instant::now() + Duration::from_secs(secs));
                        }
                    }
                    was_real_active = real_active;

                    if let Some(deadline) = auto_hide_at {
                        if Instant::now() >= deadline {
                            auto_hide_at = None;
                            if pill_mode && !real_active && !demo_mode {
                                visible = false;
                                window.set_visible(false);
                            }
                        }
                    }

                    // Dynamic Tray Icon + Tooltip
                    if let Some(ref mut t) = tray {
                        let first_active = snap.active_builds.first();
                        let status = if !snap.errors.is_empty() {
                            TrayStatus::Error
                        } else if let Some(a) = first_active {
                            match a.phase {
                                BuildPhase::Shaders => TrayStatus::Shaders,
                                BuildPhase::Error => TrayStatus::Error,
                                BuildPhase::Succeeded => TrayStatus::Done,
                                _ => TrayStatus::Cpp,
                            }
                        } else if done_badge_until
                            .map(|d| Instant::now() < d)
                            .unwrap_or(false)
                        {
                            TrayStatus::Done
                        } else {
                            TrayStatus::Idle
                        };
                        t.set_status(status);

                        let tip = match first_active {
                            Some(a) => format!(
                                "UEMon — {} ({}%) · {}",
                                a.origin.label(),
                                a.progress_pct(),
                                a.session_name
                            ),
                            None => "UEMon — Em repouso (0 builds ativos)".to_string(),
                        };
                        if tip != last_tooltip {
                            t.set_tooltip(&tip);
                            last_tooltip = tip;
                        }
                    }

                    if visible {
                        let payload = UiPayload {
                            active_builds: snap
                                .active_builds
                                .into_iter()
                                .map(|a| UiActiveBuild {
                                    pid: a.pid,
                                    origin: a.origin,
                                    session_name: a.session_name,
                                    worktree: a.worktree,
                                    target: a.target,
                                    phase: a.phase,
                                    phase_label: a.phase.label(),
                                    stage_index: a.phase.stage_index(),
                                    stages: a.stages,
                                    step: a.step,
                                    total: a.total,
                                    elapsed_secs: a.elapsed_secs,
                                    worker_count: a.worker_count,
                                    worker_label: a.worker_label,
                                    current_file: a.current_file,
                                    log_path: a.log_path,
                                })
                                .collect(),
                            queue: snap
                                .queue
                                .into_iter()
                                .map(|q| UiQueuedItem {
                                    session_id: q.session_id,
                                    project_root: q.project_root,
                                    origin: q.origin,
                                    session_name: q.session_name,
                                    target: q.target,
                                    worktree: q.worktree,
                                    reason: q.reason,
                                })
                                .collect(),
                            editing: snap
                                .editing
                                .into_iter()
                                .map(|q| UiQueuedItem {
                                    session_id: q.session_id,
                                    project_root: q.project_root,
                                    origin: q.origin,
                                    session_name: q.session_name,
                                    target: q.target,
                                    worktree: q.worktree,
                                    reason: q.reason,
                                })
                                .collect(),
                            errors: snap.errors,
                            history: snap
                                .history
                                .into_iter()
                                .map(|h| UiHistoryEntry {
                                    succeeded: h.succeeded,
                                    origin: h.origin,
                                    session_name: h.session_name,
                                    target: h.target,
                                    duration_secs: h.duration_secs,
                                    summary: h.summary,
                                    time_label: h.timestamp.format("%H:%M").to_string(),
                                })
                                .collect(),
                            tripped_circuit: snap.tripped_circuit,
                            app_ram_mb: snap.app_ram_mb,
                            watching_summary: snap.watching_summary,
                            pill_mode,
                            always_on_top,
                            demo_mode,
                            auto_pill: cfg.auto_pill,
                            autostart,
                            fail_fast: cfg.fail_fast,
                            circuit_breaker: cfg.circuit_breaker,
                        };

                        if let Ok(json) = serde_json::to_string(&payload) {
                            let script = format!(
                                "window.__UEMON_UPDATE__ && window.__UEMON_UPDATE__({});",
                                json
                            );
                            let _ = webview.evaluate_script(&script);
                        }
                    }
                }
            }
            _ => {}
        }
    });
}

fn build_snapshot(
    shared: &Arc<Mutex<MonitorSnapshot>>,
    demo_mode: bool,
    started_at: Instant,
) -> (MonitorSnapshot, bool) {
    let mut snap = shared.lock().map(|g| g.clone()).unwrap_or_default();
    let real_active = !snap.active_builds.is_empty();

    if demo_mode && !real_active {
        let secs = started_at.elapsed().as_secs();
        let step = (24 + (secs % 18)) as u32;
        let files = [
            "Module.Shadyport.3_of_5.cpp",
            "Source/Shadyport/UI/ShadyportHUD.cpp",
            "Source/Shadyport/Vehicles/ShadyportCar.cpp",
            "Source/Shadyport/Player/ShadyportCharacter.cpp",
        ];
        snap.active_builds = vec![ActiveBuild {
            pid: 14208,
            origin: BuildOrigin::Codex,
            session_name: "Fix HUD Crosshair & Aim FOV".to_string(),
            worktree: "Shadyport".to_string(),
            target: "ShadyportEditor · Win64 Development".to_string(),
            phase: BuildPhase::CppCompile,
            stages: ["UHT", "C++", "Link", "Fim"],
            step,
            total: 42,
            elapsed_secs: 68 + secs,
            worker_count: 12,
            worker_label: "12× cl.exe".to_string(),
            current_file: files[(secs as usize) % files.len()].to_string(),
            log_path: None,
        }];
        snap.queue = vec![QueuedItem {
            session_id: "demo-ready".to_string(),
            project_root: String::new(),
            origin: BuildOrigin::Antigravity,
            session_name: "Rebuild Wheel Mesh LODs".to_string(),
            target: "Shadyport".to_string(),
            worktree: "Shadyport".to_string(),
            reason: "Pronto · há 2m".to_string(),
        }];
        snap.editing = vec![QueuedItem {
            session_id: "demo-edit".to_string(),
            project_root: String::new(),
            origin: BuildOrigin::Claude,
            session_name: "Camera shoulder transition tweak".to_string(),
            target: "Shadyport".to_string(),
            worktree: "Shadyport".to_string(),
            reason: "A editar · há 5m".to_string(),
        }];
        snap.errors = vec![BuildError {
            code: "C2039".to_string(),
            file_line: "Source/Shadyport/UI/ShadyportHUD.cpp:142".to_string(),
            message: "'UpdateCrosshair': is not a member of 'AShadyportHUD'".to_string(),
            origin: BuildOrigin::Codex,
            session_name: "Fix HUD Crosshair & Aim FOV".to_string(),
        }];
        if snap.history.is_empty() {
            snap.history = vec![
                HistoryEntry {
                    timestamp: Local::now(),
                    succeeded: true,
                    origin: BuildOrigin::Codex,
                    session_name: "Fix HUD Crosshair & Aim FOV".to_string(),
                    target: "ShadyportEditor · Dev".to_string(),
                    duration_secs: 98,
                    summary: "42 ações OK".to_string(),
                    error_count: 0,
                },
                HistoryEntry {
                    timestamp: Local::now(),
                    succeeded: false,
                    origin: BuildOrigin::Antigravity,
                    session_name: "Vehicle Drift Tuning".to_string(),
                    target: "ShadyportEditor · Dev".to_string(),
                    duration_secs: 52,
                    summary: "1 erro (C2039)".to_string(),
                    error_count: 1,
                },
            ];
        }
        snap.watching_summary = "Modo Demo ativo · clica Demo para voltar".to_string();
    }

    (snap, real_active)
}

fn load_app_icon() -> (Vec<u8>, u32, u32) {
    const ICON_BYTES: &[u8] = include_bytes!("../assets/uemon_icon.png");
    if let Ok(img) = image::load_from_memory(ICON_BYTES) {
        let resized = img.resize_exact(64, 64, image::imageops::FilterType::Lanczos3);
        let rgba = resized.to_rgba8();
        return (rgba.into_raw(), 64, 64);
    }

    let size = 32u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let idx = ((y * size + x) * 4) as usize;
            let color = [17u8, 20, 27, 255];
            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    }
    (rgba, size, size)
}
