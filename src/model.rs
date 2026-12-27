use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildOrigin {
    Codex,
    Antigravity,
    Claude,
    VisualStudio,
    Rider,
    UnrealEditor,
    Terminal,
    Unknown,
}

impl BuildOrigin {
    pub fn label(self) -> &'static str {
        match self {
            BuildOrigin::Codex => "Codex",
            BuildOrigin::Antigravity => "Antigravity",
            BuildOrigin::Claude => "Claude",
            BuildOrigin::VisualStudio => "Visual Studio",
            BuildOrigin::Rider => "Rider",
            BuildOrigin::UnrealEditor => "Unreal Editor",
            BuildOrigin::Terminal => "Terminal",
            BuildOrigin::Unknown => "Sistema",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildPhase {
    Idle,
    Uht,
    CppCompile,
    Linking,
    Shaders,
    Packaging,
    Error,
    Succeeded,
}

impl BuildPhase {
    pub fn label(self) -> &'static str {
        match self {
            BuildPhase::Idle => "Em repouso",
            BuildPhase::Uht => "UnrealHeaderTool",
            BuildPhase::CppCompile => "A compilar C++",
            BuildPhase::Linking => "A fazer Link",
            BuildPhase::Shaders => "A compilar Shaders",
            BuildPhase::Packaging => "Cook / Package",
            BuildPhase::Error => "Build falhou",
            BuildPhase::Succeeded => "Concluído",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            BuildPhase::Uht
                | BuildPhase::CppCompile
                | BuildPhase::Linking
                | BuildPhase::Shaders
                | BuildPhase::Packaging
        )
    }

    pub fn stage_index(self) -> usize {
        match self {
            BuildPhase::Uht => 0,
            BuildPhase::CppCompile | BuildPhase::Shaders => 1,
            BuildPhase::Linking | BuildPhase::Packaging => 2,
            BuildPhase::Succeeded => 3,
            BuildPhase::Error => 1,
            BuildPhase::Idle => 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildError {
    pub code: String,
    pub file_line: String,
    pub message: String,
    pub origin: BuildOrigin,
    pub session_name: String,
}

#[derive(Debug, Clone)]
pub struct ActiveBuild {
    pub pid: u32,
    pub origin: BuildOrigin,
    pub session_name: String,
    pub worktree: String,
    pub target: String,
    pub phase: BuildPhase,
    pub stages: [&'static str; 4],
    pub step: u32,
    pub total: u32,
    pub elapsed_secs: u64,
    pub worker_count: u32,
    pub worker_label: String,
    pub current_file: String,
    pub log_path: Option<String>,
}

impl ActiveBuild {
    pub fn progress_ratio(&self) -> f32 {
        if self.total == 0 {
            if self.phase.is_active() { 0.15 } else { 1.0 }
        } else {
            (self.step as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }

    pub fn progress_pct(&self) -> u32 {
        (self.progress_ratio() * 100.0).round() as u32
    }
}

#[derive(Debug, Clone)]
pub struct QueuedItem {
    pub session_id: String,
    pub project_root: String,
    pub origin: BuildOrigin,
    pub session_name: String,
    pub target: String,
    pub worktree: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrippedCircuit {
    pub worktree: String,
    pub error_code: String,
    pub file_line: String,
    pub message: String,
    pub blocked_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub timestamp: DateTime<Local>,
    pub succeeded: bool,
    pub origin: BuildOrigin,
    pub session_name: String,
    pub target: String,
    pub duration_secs: u64,
    pub summary: String,
    pub error_count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct MonitorSnapshot {
    pub active_builds: Vec<ActiveBuild>,
    pub queue: Vec<QueuedItem>,
    pub editing: Vec<QueuedItem>,
    pub errors: Vec<BuildError>,
    pub history: Vec<HistoryEntry>,
    pub tripped_circuit: Option<TrippedCircuit>,
    pub app_ram_mb: f32,
    pub watching_summary: String,
    pub active_log_path: Option<String>,
}

pub fn format_duration(secs: u64) -> String {
    let m = secs / 60;
    let s = secs % 60;
    format!("{:02}:{:02}", m, s)
}
