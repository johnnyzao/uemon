use crate::model::{BuildError, BuildOrigin, BuildPhase};
use regex::Regex;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub struct LogTailer {
    path: PathBuf,
    offset: u64,
    last_modified: Option<SystemTime>,
    pub step: u32,
    pub total: u32,
    pub current_file: String,
    pub phase_hint: Option<BuildPhase>,
    pub errors: Vec<BuildError>,
    pub finished_ok: Option<bool>,
    re_step: Regex,
    re_msvc_err: Regex,
    re_lnk_err: Regex,
}

impl LogTailer {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            last_modified: None,
            step: 0,
            total: 0,
            current_file: String::new(),
            phase_hint: None,
            errors: Vec::new(),
            finished_ok: None,
            re_step: Regex::new(r"^\s*\[(\d+)/(\d+)\]\s+(.+)$").unwrap(),
            re_msvc_err: Regex::new(
                r"([^\r\n]+?\.(?:cpp|c|h|hpp|inl|cs))\s*\((\d+)(?:,\d+)?\)\s*:\s*(?:fatal\s+)?error\s+([A-Z]+\d+)\s*:\s*(.+)",
            )
            .unwrap(),
            re_lnk_err: Regex::new(r"error\s+(LNK\d+)\s*:\s*(.+)").unwrap(),
        }
    }

    pub fn set_path(&mut self, new_path: PathBuf) {
        if self.path != new_path {
            self.path = new_path;
            self.offset = 0;
            self.last_modified = None;
            self.step = 0;
            self.total = 0;
            self.current_file.clear();
            self.phase_hint = None;
            self.errors.clear();
            self.finished_ok = None;
        }
    }

    pub fn current_path(&self) -> &PathBuf {
        &self.path
    }

    pub fn reset_for_new_build(&mut self) {
        self.step = 0;
        self.total = 0;
        self.current_file.clear();
        self.phase_hint = None;
        self.errors.clear();
        self.finished_ok = None;
        // Start reading from beginning if log was just recreated, else current tail
        if let Ok(meta) = std::fs::metadata(&self.path) {
            if meta.len() < 8192 {
                self.offset = 0;
            } else {
                self.offset = meta.len().saturating_sub(4096);
            }
        } else {
            self.offset = 0;
        }
    }

    pub fn poll(&mut self, origin: BuildOrigin, session_name: &str) {
        if !Path::new(&self.path).exists() {
            return;
        }
        let Ok(meta) = std::fs::metadata(&self.path) else {
            return;
        };
        let len = meta.len();
        let modified = meta.modified().ok();

        if len < self.offset {
            // File was truncated/rotated by a new UBT run
            self.offset = 0;
            self.step = 0;
            self.total = 0;
            self.errors.clear();
            self.finished_ok = None;
            self.phase_hint = None;
        } else if len == self.offset && modified == self.last_modified {
            return;
        }
        self.last_modified = modified;

        let Ok(mut file) = File::open(&self.path) else {
            return;
        };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut reader = BufReader::new(file);
        let mut line = String::new();

        while let Ok(bytes) = reader.read_line(&mut line) {
            if bytes == 0 {
                break;
            }
            self.offset += bytes as u64;
            let trimmed = line.trim();
            self.parse_line(trimmed, origin, session_name);
            line.clear();
        }
    }

    fn parse_line(&mut self, line: &str, origin: BuildOrigin, session_name: &str) {
        if line.is_empty() {
            return;
        }

        if let Some(caps) = self.re_step.captures(line) {
            if let (Ok(s), Ok(t)) = (caps[1].parse::<u32>(), caps[2].parse::<u32>()) {
                self.step = s;
                self.total = t;
                let desc = caps[3].trim();
                self.current_file = desc.to_string();
                let lower = desc.to_ascii_lowercase();
                if lower.contains("link") || lower.contains("importlibrary") {
                    self.phase_hint = Some(BuildPhase::Linking);
                } else if lower.contains("header") || lower.contains("uht") {
                    self.phase_hint = Some(BuildPhase::Uht);
                } else {
                    self.phase_hint = Some(BuildPhase::CppCompile);
                }
            }
            return;
        }

        if let Some(caps) = self.re_msvc_err.captures(line) {
            let file_line = format!("{}:{}", caps[1].trim(), &caps[2]);
            let code = caps[3].to_string();
            let message = caps[4].trim().to_string();
            if self.errors.len() < 50
                && !self
                    .errors
                    .iter()
                    .any(|e| e.file_line == file_line && e.code == code)
            {
                self.errors.push(BuildError {
                    code,
                    file_line,
                    message,
                    origin,
                    session_name: session_name.to_string(),
                });
            }
            return;
        }

        if let Some(caps) = self.re_lnk_err.captures(line) {
            let code = caps[1].to_string();
            let message = caps[2].trim().to_string();
            if self.errors.len() < 50 && !self.errors.iter().any(|e| e.message == message) {
                self.errors.push(BuildError {
                    code,
                    file_line: "Linker".to_string(),
                    message,
                    origin,
                    session_name: session_name.to_string(),
                });
            }
            return;
        }

        if line.contains("Result: Succeeded") || line.contains("BUILD SUCCESSFUL") {
            self.finished_ok = Some(true);
        } else if line.contains("Result: Failed")
            || line.contains("BUILD FAILED")
            || line.contains("CompilationResultException")
        {
            self.finished_ok = Some(false);
        }
    }
}
