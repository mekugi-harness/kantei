use serde_json::Value;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct KagamiClient {
    bin: String,
    available: bool,
}

impl KagamiClient {
    pub fn discover(explicit_bin: Option<&str>) -> Self {
        let bin = explicit_bin.unwrap_or("kagami").to_string();
        let available = Command::new(&bin)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        Self { bin, available }
    }

    fn run_bounded(&self, args: &[String]) -> Result<Vec<u8>, String> {
        let out = Command::new("timeout")
            .args(["--kill-after=3", "15", &self.bin])
            .args(args)
            .output()
            .map_err(|e| format!("spawn kagami: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!("kagami exited {:?}: {}", out.status.code(), stderr.trim()));
        }
        Ok(out.stdout)
    }

    pub fn blast_radius(&self, repo: &Path, file: &str, symbol: &str, depth: usize) -> Result<Value, String> {
        if !self.available {
            return Err("kagami binary not available".to_string());
        }
        let args = vec![
            "--root".to_string(),
            repo.to_string_lossy().to_string(),
            "blast-radius".to_string(),
            file.to_string(),
            symbol.to_string(),
            "--depth".to_string(),
            depth.to_string(),
            "--format".to_string(),
            "json".to_string(),
        ];
        let stdout = self.run_bounded(&args)?;
        serde_json::from_slice(&stdout).map_err(|e| format!("parse kagami json: {e}"))
    }

    pub fn dead_for_paths(&self, repo: &Path, paths: &[String]) -> Option<Value> {
        if !self.available || paths.is_empty() {
            return None;
        }
        let mut args = vec!["--root".to_string(), repo.to_string_lossy().to_string()];
        for p in paths.iter().take(20) {
            args.push("--path".to_string());
            args.push(p.clone());
        }
        args.extend(["dead".to_string(), "--format".to_string(), "json".to_string()]);
        let stdout = self.run_bounded(&args).ok()?;
        serde_json::from_slice(&stdout).ok()
    }

    pub fn similar_for_paths(&self, repo: &Path, paths: &[String]) -> Option<Value> {
        if !self.available || paths.is_empty() {
            return None;
        }
        let mut args = vec!["--root".to_string(), repo.to_string_lossy().to_string()];
        for p in paths.iter().take(20) {
            args.push("--path".to_string());
            args.push(p.clone());
        }
        args.extend([
            "similar".to_string(),
            "--limit".to_string(),
            "15".to_string(),
            "--format".to_string(),
            "json".to_string(),
        ]);
        let stdout = self.run_bounded(&args).ok()?;
        serde_json::from_slice(&stdout).ok()
    }
}
