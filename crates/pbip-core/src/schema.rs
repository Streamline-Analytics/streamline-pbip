use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use url::Url;

const ALLOWED_SCHEMA_HOST: &str = "developer.microsoft.com";
const ALLOWED_SCHEMA_PREFIX: &str = "/json-schemas/fabric/";
const MAX_SCHEMA_BYTES: usize = 10 * 1024 * 1024;
const MAX_SUBSCHEMAS: usize = 100;
const NEGATIVE_CACHE_SECS: u64 = 24 * 3600;
static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
pub struct SchemaError {
    pub instance_path: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct SchemaValidationOutcome {
    pub errors: Vec<SchemaError>,
    pub fallback_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchemaDescribeResult {
    pub schema_url: String,
    pub query: Option<String>,
    pub title: Option<String>,
    pub properties: Vec<String>,
    pub matched_definitions: Value,
}

/// Strictly validate that a `$schema` or nested `$ref` URL is an HTTPS Microsoft Fabric
/// schema URL with no percent-encoding, traversal segments, query params, credentials, or off-host redirects.
pub fn validate_schema_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.contains('%') {
        bail!("Refusing percent-encoded $schema URL: {raw:?}");
    }
    let url = Url::parse(trimmed).with_context(|| format!("Invalid $schema URL: {raw:?}"))?;
    if url.scheme() != "https" {
        bail!("Refusing non-HTTPS $schema URL: {raw:?}");
    }
    if url.host_str() != Some(ALLOWED_SCHEMA_HOST) {
        bail!(
            "Refusing $schema host {:?} (only {ALLOWED_SCHEMA_HOST} is allowlisted)",
            url.host_str()
        );
    }
    if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
        bail!("Refusing $schema URL with credentials or custom port: {raw:?}");
    }
    let p = url.path();
    if !p.starts_with(ALLOWED_SCHEMA_PREFIX) || !p.ends_with(".json") {
        bail!("Refusing $schema path {p:?} (must start with {ALLOWED_SCHEMA_PREFIX} and end with .json)");
    }
    if !p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-')) {
        bail!("Refusing $schema path with unexpected characters: {p:?}");
    }
    if p.contains("..") || p.contains("//") || p.contains("/.") || url.query().is_some() || url.fragment().is_some() {
        bail!("Refusing $schema URL with traversal, empty segment, query, or fragment: {raw:?}");
    }
    Ok(url)
}

pub fn default_cache_dir() -> Result<PathBuf> {
    if let Ok(custom) = std::env::var("STREAMLINE_PBIP_CACHE_DIR") {
        if !custom.trim().is_empty() {
            return Ok(PathBuf::from(custom).join("schemas"));
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| anyhow!("Neither HOME nor USERPROFILE is set"))?;
    Ok(PathBuf::from(home).join(".cache").join("streamline-pbip").join("schemas"))
}

fn cache_key(url: &str) -> String {
    let mut h = Sha256::new();
    h.update(url.as_bytes());
    let d = h.finalize();
    let mut hex = String::with_capacity(64);
    for b in d {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Pure in-memory retriever backed strictly by pre-fetched, host-allowlisted schemas.
/// Guarantees `jsonschema` itself NEVER makes un-audited network or filesystem calls.
struct PreloadedRetriever {
    schemas: HashMap<String, Value>,
}

impl jsonschema::Retrieve for PreloadedRetriever {
    fn retrieve(
        &self,
        uri: &jsonschema::Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let key = uri.as_str().split('#').next().unwrap_or(uri.as_str());
        self.schemas
            .get(key)
            .cloned()
            .ok_or_else(|| format!("Schema resource not preloaded/allowlisted: {key}").into())
    }
}

/// Sanitize Microsoft TypeScript-generated `$ref` fragments containing raw `<` / `>`
/// (e.g. `#/definitions/DecomposedTree<QueryExpressionContainer>` in bookmark/2.1.0)
/// so strict RFC 3986 URI parsing in `jsonschema` succeeds cleanly.
fn sanitize_ms_schema_refs(val: &mut Value) {
    match val {
        Value::Object(m) => {
            if let Some(Value::String(r)) = m.get_mut("$ref") {
                if r.contains('<') || r.contains('>') {
                    *r = r.replace('<', "%3C").replace('>', "%3E");
                }
            }
            for v in m.values_mut() {
                sanitize_ms_schema_refs(v);
            }
        }
        Value::Array(a) => {
            for v in a {
                sanitize_ms_schema_refs(v);
            }
        }
        _ => {}
    }
}

pub struct SchemaRegistry {
    cache_dir: PathBuf,
    offline: bool,
    client: reqwest::Client,
    raw_schemas: HashMap<String, Value>,
    validators: HashMap<String, jsonschema::Validator>,
    missing_urls: HashSet<String>,
    resolved_fallbacks: HashMap<String, String>,
}

impl SchemaRegistry {
    pub fn new(offline: bool) -> Result<Self> {
        let cache_dir = default_cache_dir()?;
        Self::with_cache_dir(cache_dir, offline)
    }

    pub fn with_cache_dir(cache_dir: PathBuf, offline: bool) -> Result<Self> {
        std::fs::create_dir_all(&cache_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o700));
        }

        let policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 3 {
                return attempt.error("too many redirects");
            }
            if validate_schema_url(attempt.url().as_str()).is_err() {
                return attempt.error("blocked off-host schema redirect");
            }
            attempt.follow()
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(policy)
            .user_agent("streamline-pbip/0.1")
            .build()?;

        Ok(Self {
            cache_dir,
            offline,
            client,
            raw_schemas: HashMap::new(),
            validators: HashMap::new(),
            missing_urls: HashSet::new(),
            resolved_fallbacks: HashMap::new(),
        })
    }

    pub fn set_offline(&mut self, offline: bool) {
        self.offline = offline;
    }

    fn write_cache_file_safe(&self, dest: &PathBuf, bytes: &[u8]) -> Result<()> {
        let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let fname = dest
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("schema");
        let tmp = self
            .cache_dir
            .join(format!(".{fname}.tmp-{}-{seq}", std::process::id()));

        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        if let Err(e) = f.write_all(bytes) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        drop(f);
        if dest
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(&tmp);
            bail!("Refusing to overwrite symlinked cache entry {}", dest.display());
        }
        if let Err(e) = std::fs::rename(&tmp, dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    pub async fn get_schema_json(&mut self, raw_url: &str) -> Result<Value> {
        let url = validate_schema_url(raw_url)?;
        let canonical = url.as_str().to_string();
        if let Some(v) = self.raw_schemas.get(&canonical) {
            return Ok(v.clone());
        }
        if self.missing_urls.contains(&canonical) {
            bail!("Schema not published on Microsoft CDN (cached 404): {canonical}");
        }

        let key = cache_key(&canonical);
        let cache_file = self.cache_dir.join(format!("{key}.json"));
        if let Ok(meta) = std::fs::symlink_metadata(&cache_file) {
            if !meta.file_type().is_symlink() && meta.len() <= MAX_SCHEMA_BYTES as u64 {
                if let Ok(bytes) = std::fs::read(&cache_file) {
                    if let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) {
                        sanitize_ms_schema_refs(&mut v);
                        self.raw_schemas.insert(canonical, v.clone());
                        return Ok(v);
                    }
                }
            }
            // Corrupt/oversized cache entry: remove if online so we can re-fetch cleanly
            if !self.offline {
                let _ = std::fs::remove_file(&cache_file);
            }
        }

        let neg_file = self.cache_dir.join(format!("{key}.404"));
        if let Ok(meta) = std::fs::symlink_metadata(&neg_file) {
            if !meta.file_type().is_symlink() {
                if let Ok(modified) = meta.modified() {
                    if SystemTime::now()
                        .duration_since(modified)
                        .map(|d| d.as_secs() < NEGATIVE_CACHE_SECS)
                        .unwrap_or(false)
                    {
                        self.missing_urls.insert(canonical.clone());
                        bail!("Schema not published on Microsoft CDN (cached 404): {canonical}");
                    }
                }
            }
        }

        if self.offline {
            bail!("Schema not in offline cache: {canonical}");
        }

        let mut resp = self
            .client
            .get(url.clone())
            .send()
            .await
            .with_context(|| format!("Failed to fetch schema {canonical}"))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            let _ = self.write_cache_file_safe(&neg_file, canonical.as_bytes());
            self.missing_urls.insert(canonical.clone());
            bail!("HTTP 404 Not Found fetching schema {canonical}");
        }
        if !resp.status().is_success() {
            bail!("HTTP {} fetching schema {canonical}", resp.status());
        }
        if let Some(cl) = resp.content_length() {
            if cl > MAX_SCHEMA_BYTES as u64 {
                bail!("Schema {canonical} exceeds {MAX_SCHEMA_BYTES} bytes");
            }
        }

        // Stream response with strict per-chunk memory cap (prevents chunked OOM DoS)
        let mut bytes: Vec<u8> = Vec::with_capacity(64 * 1024);
        while let Some(chunk) = resp.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > MAX_SCHEMA_BYTES {
                bail!("Schema {canonical} exceeded {MAX_SCHEMA_BYTES} bytes during streaming");
            }
            bytes.extend_from_slice(&chunk);
        }

        let mut v: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid JSON in fetched schema {canonical}"))?;
        let _ = self.write_cache_file_safe(&cache_file, &bytes);
        sanitize_ms_schema_refs(&mut v);
        self.raw_schemas.insert(canonical, v.clone());
        Ok(v)
    }

    async fn preload_schema_graph(&mut self, root_url: &str) -> Result<Value> {
        let root_schema = self.get_schema_json(root_url).await?;
        let mut queue: VecDeque<(String, Value)> = VecDeque::new();
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(root_url.to_string());
        queue.push_back((root_url.to_string(), root_schema.clone()));

        while let Some((base_url, doc)) = queue.pop_front() {
            let mut refs = Vec::new();
            collect_external_refs(&doc, &mut refs);
            let Ok(base) = Url::parse(&base_url) else {
                continue;
            };
            for raw_ref in refs {
                let without_frag = raw_ref.split('#').next().unwrap_or("");
                if without_frag.is_empty() {
                    continue;
                }
                let Ok(resolved) = base.join(without_frag) else {
                    continue;
                };
                let mut clean = resolved;
                clean.set_fragment(None);
                let target_str = clean.as_str().to_string();
                if visited.contains(&target_str) {
                    continue;
                }
                if visited.len() >= MAX_SUBSCHEMAS {
                    bail!("Schema $ref graph exceeded maximum of {MAX_SUBSCHEMAS} sub-schemas");
                }
                if validate_schema_url(&target_str).is_err() {
                    continue;
                }
                visited.insert(target_str.clone());
                let sub = self.get_schema_json(&target_str).await?;
                queue.push_back((target_str, sub));
            }
        }
        Ok(root_schema)
    }

    async fn ensure_compiled(&mut self, canonical: &str) -> Result<()> {
        if self.validators.contains_key(canonical) {
            return Ok(());
        }
        let schema_json = self.preload_schema_graph(canonical).await?;
        let retriever = PreloadedRetriever {
            schemas: self.raw_schemas.clone(),
        };
        let validator = jsonschema::options()
            .with_retriever(retriever)
            .build(&schema_json)
            .map_err(|e| anyhow!("Failed to compile schema {canonical}: {e}"))?;
        self.validators.insert(canonical.to_string(), validator);
        Ok(())
    }

    pub async fn validate_with_fallback(
        &mut self,
        schema_url: &str,
        instance: &Value,
    ) -> Result<SchemaValidationOutcome> {
        let url = validate_schema_url(schema_url)?;
        let key = url.as_str().to_string();

        let (active_key, fallback_url) = if self.validators.contains_key(&key) {
            (key.clone(), None)
        } else if let Some(fb) = self.resolved_fallbacks.get(&key).cloned() {
            (fb.clone(), Some(fb))
        } else {
            match self.ensure_compiled(&key).await {
                Ok(()) => (key.clone(), None),
                Err(orig_err) => {
                    let can_fallback = self.missing_urls.contains(&key) || self.offline;
                    let mut found: Option<String> = None;
                    if can_fallback {
                        for cand in minor_fallback_candidates(&key) {
                            if self.ensure_compiled(&cand).await.is_ok() {
                                self.resolved_fallbacks.insert(key.clone(), cand.clone());
                                found = Some(cand);
                                break;
                            }
                        }
                    }
                    match found {
                        Some(fb) => (fb.clone(), Some(fb)),
                        None => return Err(orig_err),
                    }
                }
            }
        };

        let validator = self.validators.get(&active_key).unwrap();
        let is_fallback = fallback_url.is_some();
        let errs: Vec<SchemaError> = validator
            .iter_errors(instance)
            .filter(|e| !(is_fallback && e.instance_path.as_str() == "/$schema"))
            .take(25)
            .map(|e| SchemaError {
                instance_path: e.instance_path.to_string(),
                message: e.to_string(),
            })
            .collect();
        Ok(SchemaValidationOutcome {
            errors: errs,
            fallback_url,
        })
    }

    pub async fn validate(&mut self, schema_url: &str, instance: &Value) -> Result<Vec<SchemaError>> {
        Ok(self.validate_with_fallback(schema_url, instance).await?.errors)
    }

    pub async fn describe(&mut self, schema_url: &str, query: Option<&str>) -> Result<SchemaDescribeResult> {
        let (effective_url, schema) = match self.get_schema_json(schema_url).await {
            Ok(s) => (schema_url.to_string(), s),
            Err(orig_err) => {
                let mut found = None;
                for cand in minor_fallback_candidates(schema_url) {
                    if let Ok(s) = self.get_schema_json(&cand).await {
                        found = Some((cand, s));
                        break;
                    }
                }
                match found {
                    Some(pair) => pair,
                    None => return Err(orig_err),
                }
            }
        };
        let title = schema
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let mut properties: Vec<String> = schema
            .get("properties")
            .and_then(|v| v.as_object())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        properties.sort();

        let defs = schema
            .get("definitions")
            .or_else(|| schema.get("$defs"))
            .and_then(|v| v.as_object());

        let matched = if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
            let ql = q.to_ascii_lowercase();
            let mut out = serde_json::Map::new();
            if let Some(dmap) = defs {
                for (k, v) in dmap {
                    if k.to_ascii_lowercase().contains(&ql) {
                        out.insert(k.clone(), summarize_def(v));
                        if out.len() >= 15 {
                            break;
                        }
                    }
                }
            }
            if let Some(pmap) = schema.get("properties").and_then(|v| v.as_object()) {
                for (k, v) in pmap {
                    if k.to_ascii_lowercase().contains(&ql) {
                        out.insert(format!("property:{k}"), summarize_def(v));
                    }
                }
            }
            Value::Object(out)
        } else {
            let def_names: Vec<String> = defs
                .map(|m| {
                    let mut ks: Vec<String> = m.keys().cloned().collect();
                    ks.sort();
                    ks.into_iter().take(60).collect()
                })
                .unwrap_or_default();
            json!({ "definitionsSample": def_names, "totalDefinitions": defs.map(|m| m.len()).unwrap_or(0) })
        };

        Ok(SchemaDescribeResult {
            schema_url: effective_url,
            query: query.map(|s| s.to_string()),
            title,
            properties,
            matched_definitions: matched,
        })
    }
}

/// Generate descending same-major minor-version fallback schema URLs when Microsoft Desktop
/// emits an unpublished minor version (e.g. `visualContainer/2.15.0/schema.json`).
/// Capped at 24 candidates and re-validated through `validate_schema_url`.
pub fn minor_fallback_candidates(raw_url: &str) -> Vec<String> {
    let Ok(url) = validate_schema_url(raw_url) else {
        return Vec::new();
    };
    let path = url.path();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 3 || *segs.last().unwrap() != "schema.json" {
        return Vec::new();
    }
    let ver_idx = segs.len() - 2;
    let ver_parts: Vec<&str> = segs[ver_idx].split('.').collect();
    if ver_parts.len() != 3
        || !ver_parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Vec::new();
    }
    let Ok(major) = ver_parts[0].parse::<u32>() else {
        return Vec::new();
    };
    let Ok(minor) = ver_parts[1].parse::<u32>() else {
        return Vec::new();
    };
    let Ok(patch) = ver_parts[2].parse::<u32>() else {
        return Vec::new();
    };

    let prefix = format!("https://{}/{}", ALLOWED_SCHEMA_HOST, segs[..ver_idx].join("/"));
    let mut out = Vec::new();
    if patch > 0 {
        let cand = format!("{prefix}/{major}.{minor}.0/schema.json");
        if validate_schema_url(&cand).is_ok() {
            out.push(cand);
        }
    }
    let mut m = minor;
    while m > 0 && out.len() < 24 {
        m -= 1;
        let cand = format!("{prefix}/{major}.{m}.0/schema.json");
        if validate_schema_url(&cand).is_ok() {
            out.push(cand);
        }
    }
    out
}

fn collect_external_refs(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::Object(m) => {
            if let Some(r) = m.get("$ref").and_then(|v| v.as_str()) {
                if !r.starts_with('#') {
                    out.push(r.to_string());
                }
            }
            for v in m.values() {
                collect_external_refs(v, out);
            }
        }
        Value::Array(a) => {
            for v in a {
                collect_external_refs(v, out);
            }
        }
        _ => {}
    }
}

fn summarize_def(v: &Value) -> Value {
    let mut m = serde_json::Map::new();
    if let Some(desc) = v.get("description") {
        m.insert("description".into(), desc.clone());
    }
    if let Some(t) = v.get("type") {
        m.insert("type".into(), t.clone());
    }
    if let Some(en) = v.get("enum") {
        m.insert("enum".into(), en.clone());
    }
    if let Some(req) = v.get("required") {
        m.insert("required".into(), req.clone());
    }
    if let Some(props) = v.get("properties").and_then(|p| p.as_object()) {
        let mut keys: Vec<String> = props.keys().cloned().collect();
        keys.sort();
        m.insert("properties".into(), json!(keys));
    }
    if let Some(r) = v.get("$ref") {
        m.insert("$ref".into(), r.clone());
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_url_allowlist_blocks_ssrf_and_percent_encoding() {
        assert!(validate_schema_url(
            "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.11.0/schema.json"
        ).is_ok());
        assert!(validate_schema_url("http://developer.microsoft.com/json-schemas/fabric/a.json").is_err());
        assert!(validate_schema_url("https://evil.example.com/json-schemas/fabric/a.json").is_err());
        assert!(validate_schema_url("https://169.254.169.254/latest/meta-data/a.json").is_err());
        assert!(validate_schema_url("https://developer.microsoft.com/json-schemas/fabric/../secret.json").is_err());
        assert!(validate_schema_url("https://developer.microsoft.com/json-schemas/fabric/%2e%2e/secret.json").is_err());
        assert!(validate_schema_url("https://developer.microsoft.com/json-schemas/fabric/a.json?x=1").is_err());
    }

    #[test]
    fn minor_fallback_candidates_descend_same_major() {
        let cands = minor_fallback_candidates(
            "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.15.0/schema.json",
        );
        assert_eq!(cands.len(), 15);
        assert_eq!(
            cands[0],
            "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.14.0/schema.json"
        );
        assert_eq!(
            cands[14],
            "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.0.0/schema.json"
        );
        // Huge minor numbers are capped at 24 probes
        let capped = minor_fallback_candidates(
            "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.9999.0/schema.json",
        );
        assert_eq!(capped.len(), 24);
    }

    #[tokio::test]
    async fn offline_validation_falls_back_to_cached_published_minor() {
        let dir = tempfile::tempdir().unwrap();
        let fallback_url = "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.7.0/schema.json";
        let requested_url = "https://developer.microsoft.com/json-schemas/fabric/item/report/definition/visualContainer/2.15.0/schema.json";
        let schema_doc = json!({
            "type": "object",
            "required": ["$schema", "name"],
            "properties": {
                "$schema": { "const": fallback_url },
                "name": { "type": "string" }
            }
        });
        let key = cache_key(fallback_url);
        std::fs::write(
            dir.path().join(format!("{key}.json")),
            serde_json::to_vec(&schema_doc).unwrap(),
        )
        .unwrap();

        let mut reg = SchemaRegistry::with_cache_dir(dir.path().to_path_buf(), true).unwrap();
        let ok = reg
            .validate_with_fallback(
                requested_url,
                &json!({ "$schema": requested_url, "name": "v1" }),
            )
            .await
            .unwrap();
        assert_eq!(ok.fallback_url.as_deref(), Some(fallback_url));
        assert!(ok.errors.is_empty());

        let bad = reg
            .validate_with_fallback(
                requested_url,
                &json!({ "$schema": requested_url, "name": 123 }),
            )
            .await
            .unwrap();
        assert_eq!(bad.fallback_url.as_deref(), Some(fallback_url));
        assert_eq!(bad.errors.len(), 1);
    }
}
