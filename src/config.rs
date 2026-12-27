use crate::model::HistoryEntry;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "UEMon";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub poll_interval_ms: u64,
    pub show_toasts: bool,
    pub always_on_top: bool,
    #[serde(default = "default_true")]
    pub auto_pill: bool,
    #[serde(default = "default_true")]
    pub fail_fast: bool,
    #[serde(default = "default_true")]
    pub circuit_breaker: bool,
    pub watch_projects: Vec<PathBuf>,
    pub ubt_log_paths: Vec<PathBuf>,
}

fn default_true() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        let mut ubt_log_paths = Vec::new();
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            ubt_log_paths.push(
                PathBuf::from(local_app_data)
                    .join("UnrealBuildTool")
                    .join("Log.txt"),
            );
        }

        Self {
            poll_interval_ms: 1000,
            show_toasts: true,
            always_on_top: true,
            auto_pill: true,
            fail_fast: true,
            circuit_breaker: true,
            watch_projects: Vec::new(),
            ubt_log_paths,
        }
    }
}

pub fn app_data_dir() -> PathBuf {
    if let Some(dirs) = ProjectDirs::from("dev", "uemon", "UEMon") {
        let dir = dirs.data_local_dir().to_path_buf();
        let _ = fs::create_dir_all(&dir);
        return dir;
    }
    PathBuf::from(".")
}

pub fn load_config() -> AppConfig {
    let config_path = app_data_dir().join("uemon.toml");
    if let Ok(raw) = fs::read_to_string(&config_path) {
        if let Ok(cfg) = toml::from_str::<AppConfig>(&raw) {
            return cfg;
        }
    }
    let cfg = AppConfig::default();
    save_config(&cfg);
    cfg
}

pub fn save_config(cfg: &AppConfig) {
    let config_path = app_data_dir().join("uemon.toml");
    if let Ok(serialized) = toml::to_string_pretty(cfg) {
        let _ = fs::write(&config_path, serialized);
    }
}

pub fn load_history() -> Vec<HistoryEntry> {
    let path = app_data_dir().join("history.json");
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(items) = serde_json::from_str::<Vec<HistoryEntry>>(&raw) {
            return items;
        }
    }
    Vec::new()
}

pub fn save_history(history: &[HistoryEntry]) {
    let path = app_data_dir().join("history.json");
    let capped: Vec<&HistoryEntry> = history.iter().take(40).collect();
    if let Ok(raw) = serde_json::to_string_pretty(&capped) {
        let _ = fs::write(path, raw);
    }
}

pub fn is_autostart_enabled() -> bool {
    Command::new("reg")
        .args(["query", RUN_REG_KEY, "/v", RUN_VALUE_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn set_autostart(enable: bool) -> bool {
    if enable {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let value = format!("\"{}\" --minimized", exe.display());
        Command::new("reg")
            .args([
                "add",
                RUN_REG_KEY,
                "/v",
                RUN_VALUE_NAME,
                "/t",
                "REG_SZ",
                "/d",
                &value,
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    } else {
        Command::new("reg")
            .args(["delete", RUN_REG_KEY, "/v", RUN_VALUE_NAME, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

pub fn open_log_file(path: &PathBuf) {
    if path.exists() {
        let _ = Command::new("cmd")
            .args(["/C", "start", "", &path.to_string_lossy()])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    } else if let Some(parent) = path.parent() {
        if parent.exists() {
            let _ = Command::new("explorer")
                .arg(parent)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
    }
}

pub fn clear_history() {
    let path = app_data_dir().join("history.json");
    let _ = fs::write(path, "[]");
}

pub fn kill_build_process(pid: u32, is_shaders_only: bool, also_cleanup_workers: bool) {
    if is_shaders_only || pid == 0 {
        let _ = Command::new("taskkill")
            .args(["/IM", "ShaderCompileWorker.exe", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        return;
    }

    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();

    if also_cleanup_workers {
        for img in [
            "cl.exe",
            "clang-cl.exe",
            "link.exe",
            "lld-link.exe",
            "UnrealHeaderTool.exe",
            "UbaAgent.exe",
        ] {
            let _ = Command::new("taskkill")
                .args(["/IM", img, "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
    }
}

pub fn kill_all_unreal_builds(active_pids: &[u32]) {
    for &pid in active_pids {
        if pid != 0 {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }
    }
    for img in [
        "UnrealBuildTool.exe",
        "AutomationTool.exe",
        "UnrealHeaderTool.exe",
        "LiveCodingConsole.exe",
        "ShaderCompileWorker.exe",
        "UbaAgent.exe",
        "cl.exe",
        "clang-cl.exe",
        "link.exe",
        "lld-link.exe",
    ] {
        let _ = Command::new("taskkill")
            .args(["/IM", img, "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}
