use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const CACHE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone)]
pub struct StageCache {
    enabled: bool,
    dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedStageEntry {
    schema_version: u32,
    kantei_version: String,
    stage: String,
    text: String,
}

#[derive(Debug, Clone)]
pub struct StageCacheKeyInput<'a> {
    pub base_sha: &'a str,
    pub head_sha: &'a str,
    pub stage_name: &'a str,
    pub payload: &'a str,
    pub backend: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
    pub service_tier: &'a str,
    pub pr_context: &'a str,
}

impl StageCache {
    pub fn new(enabled: bool) -> Self {
        let dir = if enabled { default_cache_dir() } else { None };
        Self { enabled, dir }
    }

    #[cfg(test)]
    pub fn with_dir(dir: PathBuf) -> Self {
        Self {
            enabled: true,
            dir: Some(dir),
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let path = self.entry_path(key)?;
        let raw = std::fs::read_to_string(path).ok()?;
        let parsed: CachedStageEntry = serde_json::from_str(&raw).ok()?;
        if parsed.schema_version != CACHE_SCHEMA_VERSION
            || parsed.kantei_version != env!("CARGO_PKG_VERSION")
        {
            return None;
        }
        Some(parsed.text)
    }

    pub fn put(&self, key: &str, stage: &str, text: &str) {
        if !self.enabled {
            return;
        }
        let Some(path) = self.entry_path(key) else {
            return;
        };
        if let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let entry = CachedStageEntry {
            schema_version: CACHE_SCHEMA_VERSION,
            kantei_version: env!("CARGO_PKG_VERSION").to_string(),
            stage: stage.to_string(),
            text: text.to_string(),
        };
        let Ok(bytes) = serde_json::to_vec(&entry) else {
            return;
        };
        let tmp_path = path.with_extension(format!("tmp.{}", std::process::id()));
        if std::fs::write(&tmp_path, bytes).is_ok() {
            let _ = std::fs::rename(&tmp_path, &path);
        }
    }

    fn entry_path(&self, key: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        Some(dir.join(format!("{key}.json")))
    }
}

pub fn compute_cache_key(input: &StageCacheKeyInput<'_>) -> String {
    let mut h1 = Fnv1a64::new(0xcbf2_9ce4_8422_2325);
    let mut h2 = Fnv1a64::new(0x8422_2325_cbf2_9ce4);
    for part in [
        env!("CARGO_PKG_VERSION"),
        input.base_sha,
        input.head_sha,
        input.stage_name,
        input.backend,
        input.model,
        input.effort,
        input.service_tier,
        input.pr_context,
        input.payload,
    ] {
        h1.update_field(part.as_bytes());
        h2.update_field_rev(part.as_bytes());
    }
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

pub fn hash_str(input: &str) -> String {
    let mut h1 = Fnv1a64::new(0xcbf2_9ce4_8422_2325);
    let mut h2 = Fnv1a64::new(0x8422_2325_cbf2_9ce4);
    h1.update_field(input.as_bytes());
    h2.update_field_rev(input.as_bytes());
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

pub(crate) fn kantei_cache_root() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(Path::new(trimmed).join("kantei"));
        }
    }
    let home = std::env::var("HOME").ok()?;
    let trimmed = home.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(Path::new(trimmed).join(".cache").join("kantei"))
}

fn default_cache_dir() -> Option<PathBuf> {
    Some(kantei_cache_root()?.join("stages"))
}

struct Fnv1a64(u64);

impl Fnv1a64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn update_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn update_field(&mut self, bytes: &[u8]) {
        self.update_bytes(&(bytes.len() as u64).to_le_bytes());
        self.update_bytes(bytes);
    }

    fn update_field_rev(&mut self, bytes: &[u8]) {
        self.update_bytes(&(bytes.len() as u64).to_be_bytes());
        for &b in bytes.iter().rev() {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stage_cache_roundtrip_and_key_sensitivity() {
        let dir = std::env::temp_dir().join(format!("kantei-stage-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = StageCache::with_dir(dir.clone());

        let base_in = StageCacheKeyInput {
            base_sha: "aaaa",
            head_sha: "bbbb",
            stage_name: "shard_critic_0",
            payload: "diff content",
            backend: "openai",
            model: "gpt-6.1-terra",
            effort: "xhigh",
            service_tier: "fast",
            pr_context: "intent",
        };
        let k1 = compute_cache_key(&base_in);
        let k_same = compute_cache_key(&base_in);
        assert_eq!(k1, k_same);

        let mut diff_head = base_in.clone();
        diff_head.head_sha = "cccc";
        assert_ne!(k1, compute_cache_key(&diff_head));

        let mut diff_model = base_in.clone();
        diff_model.model = "opus";
        assert_ne!(k1, compute_cache_key(&diff_model));

        let mut diff_pr = base_in.clone();
        diff_pr.pr_context = "changed intent";
        assert_ne!(k1, compute_cache_key(&diff_pr));

        assert_eq!(cache.get(&k1), None);
        cache.put(&k1, "shard_critic_0", r#"{"candidates":[]}"#);
        assert_eq!(cache.get(&k1).as_deref(), Some(r#"{"candidates":[]}"#));

        let disabled = StageCache::new(false);
        assert_eq!(disabled.get(&k1), None);

        std::fs::write(dir.join(format!("{k1}.json")), "{not valid json").unwrap();
        assert_eq!(cache.get(&k1), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
