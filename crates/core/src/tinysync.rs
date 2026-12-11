//! TinySync configuration, placeholder stub payloads, rule resolution (`ZoneMap`), status
//! summaries, and RPC wire models.
//!
//! Pure data and `Fs`-backed helpers with zero Windows API dependencies so `arke-core` builds
//! identically on every target.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::entry::{Entry, EntryKind};
use crate::fs::Fs;
use crate::path::{key, key_within};

/// Suffix of every TinySync placeholder file on disk (`DESIGN §13.4`).
pub const STUB_SUFFIX: &str = ".tinysync-placeholder";

/// Per-root hidden directory holding markers, locks, temp files and historical versions.
pub const META_DIR: &str = ".tinysync";

/// Strips `.tinysync-placeholder` (case-insensitive) when `name` has a non-empty stem before it.
pub fn strip_stub_suffix(name: &str) -> Option<&str> {
    if name.len() <= STUB_SUFFIX.len() {
        return None;
    }
    let split = name.len() - STUB_SUFFIX.len();
    if !name.is_char_boundary(split) {
        return None;
    }
    name[split..]
        .eq_ignore_ascii_case(STUB_SUFFIX)
        .then_some(&name[..split])
}

/// Whether `name` ends with `.tinysync-placeholder` (case-insensitive) after a non-empty stem.
pub fn is_stub_name(name: &str) -> bool {
    strip_stub_suffix(name).is_some()
}

/// Returns `name` without `.tinysync-placeholder` if it is a stub name, otherwise `name` unchanged.
pub fn logical_file_name(name: &str) -> &str {
    strip_stub_suffix(name).unwrap_or(name)
}

/// Appends `.tinysync-placeholder` to `logical_name` unless it already carries the suffix.
pub fn stub_file_name(logical_name: &str) -> String {
    if is_stub_name(logical_name) {
        logical_name.to_owned()
    } else {
        format!("{logical_name}{STUB_SUFFIX}")
    }
}

/// Metadata decoded from a managed `<name>.tinysync-placeholder` JSON payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceholderMeta {
    /// Target file name without `.tinysync-placeholder`.
    pub target_name: Arc<str>,
    /// Size of the real content file in bytes.
    pub real_size: u64,
    /// Last-write timestamp of the real content file.
    pub modified: Option<SystemTime>,
    /// Full path where the real content resides (NAS share or source machine path).
    pub content_path: Arc<str>,
    /// Relative path inside the pair when the stub was written (`DESIGN §13.6` move tracking).
    pub rel_path: Option<Arc<str>>,
    /// Lowercase GUID of the pair that created this stub.
    pub pair_id: Option<Arc<str>>,
    /// Machine name that created this stub.
    pub machine: Arc<str>,
}

impl PlaceholderMeta {
    /// Whether this stub is a reverse `DeviceOnly` marker written by another device onto the NAS
    /// (its `pair_id` belongs to another device's pair rather than `local_pair_id`).
    pub fn is_remote_device_marker(&self, local_pair_id: &str) -> bool {
        self.pair_id
            .as_deref()
            .is_some_and(|pid| !pid.eq_ignore_ascii_case(local_pair_id))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawStubDto {
    #[serde(default)]
    tiny_sync_placeholder: i32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: i64,
    #[serde(default)]
    modified_utc: Option<String>,
    #[serde(default)]
    content_path: String,
    #[serde(default)]
    rel_path: Option<String>,
    #[serde(default)]
    pair_id: Option<String>,
    #[serde(default)]
    machine: Option<String>,
}

/// Parses an ISO-8601 / RFC-3339 timestamp string into [`SystemTime`].
pub fn parse_iso_timestamp(raw: &str) -> Option<SystemTime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let ts: jiff::Timestamp = if trimmed.ends_with('Z')
        || trimmed.ends_with('z')
        || trimmed.contains('+')
        || trimmed.len() > 19 && trimmed[19..].contains('-')
    {
        trimmed.parse().ok()?
    } else {
        format!("{trimmed}Z").parse().ok()?
    };
    let secs = ts.as_second();
    let nanos = ts.subsec_nanosecond().unsigned_abs();
    if secs >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs.cast_unsigned(), nanos))
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(Duration::new(secs.unsigned_abs(), nanos))
    }
}

/// Parses the JSON bytes of a `.tinysync-placeholder` file. Returns `None` if unreadable or not a
/// TinySync-managed placeholder (`TinySyncPlaceholder != 1`).
pub fn parse_stub_bytes(bytes: &[u8], disk_name: &str) -> Option<PlaceholderMeta> {
    // Strip optional UTF-8 BOM.
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let dto: RawStubDto = serde_json::from_slice(bytes).ok()?;
    if dto.tiny_sync_placeholder != 1 || dto.name.is_empty() || dto.content_path.is_empty() {
        return None;
    }
    let target_name: Arc<str> = strip_stub_suffix(disk_name)
        .filter(|s| !s.is_empty())
        .map_or_else(|| Arc::from(dto.name.as_str()), Arc::from);
    let real_size = u64::try_from(dto.size).unwrap_or(0);
    let modified = dto.modified_utc.as_deref().and_then(parse_iso_timestamp);
    let rel_path = dto
        .rel_path
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(Arc::from);
    let pair_id = dto
        .pair_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Arc::from(s.to_ascii_lowercase()));
    let machine: Arc<str> = dto
        .machine
        .as_deref()
        .map_or_else(|| Arc::from(""), Arc::from);
    Some(PlaceholderMeta {
        target_name,
        real_size,
        modified,
        content_path: Arc::from(dto.content_path.as_str()),
        rel_path,
        pair_id,
        machine,
    })
}

/// Enriches `.tinysync-placeholder` entries in `entries` using `fs` on a background thread, and
/// folds away stale M3 stubs when the real target file sits in the same directory (`DESIGN §13.4`).
///
/// Folders without any `.tinysync-placeholder` item return immediately without allocating or reading.
pub fn enrich_entries(fs: &dyn Fs, dir: &Path, entries: &mut Vec<Entry>) {
    if !entries
        .iter()
        .any(|e| e.kind == EntryKind::File && is_stub_name(&e.name))
    {
        return;
    }
    let real_keys: HashSet<Arc<str>> = entries
        .iter()
        .filter(|e| !(e.kind == EntryKind::File && is_stub_name(&e.name)))
        .map(|e| Arc::clone(&e.sort_key))
        .collect();

    let mut kept = Vec::with_capacity(entries.len());
    for mut entry in entries.drain(..) {
        if entry.kind == EntryKind::File && is_stub_name(&entry.name) {
            match fs
                .read(&dir.join(&*entry.name), 32 * 1024)
                .ok()
                .and_then(|bytes| parse_stub_bytes(&bytes, &entry.name))
            {
                Some(meta) => {
                    let target_key = meta.target_name.to_lowercase();
                    if real_keys.contains(target_key.as_str()) {
                        // M3 stale leftover next to a real file: hide to prevent duplicate rows.
                        continue;
                    }
                    entry.apply_placeholder(meta);
                }
                None => {
                    // Ordinary user file that merely ends with `.tinysync-placeholder`.
                    entry.clear_placeholder_disguise();
                }
            }
        }
        kept.push(entry);
    }
    *entries = kept;
}

/// Disguises a single entry read during a folder-watch delta.
pub fn enrich_single_entry(fs: &dyn Fs, dir: &Path, mut entry: Entry) -> Entry {
    if entry.kind == EntryKind::File && is_stub_name(&entry.name) {
        match fs
            .read(&dir.join(&*entry.name), 32 * 1024)
            .ok()
            .and_then(|bytes| parse_stub_bytes(&bytes, &entry.name))
        {
            Some(meta) => entry.apply_placeholder(meta),
            None => entry.clear_placeholder_disguise(),
        }
    }
    entry
}

// ───────────────────────── Config & ZoneMap ─────────────────────────

/// TinySync pair sync mode (`Models.cs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncMode {
    /// Changes on either side propagate; placeholders supported.
    #[default]
    TwoWay,
    /// Right is made identical to Left.
    Mirror,
    /// Left to Right without deleting on Right.
    Backup,
}

/// "On this device" placeholder rule (`DESIGN §13.1`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnDevice {
    /// Download and keep up to date locally.
    #[default]
    Keep,
    /// Kept on the NAS; local copy may stay as a placeholder.
    OnlineOnly,
}

/// "Upload" placeholder rule (`DESIGN §13.1`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UploadPolicy {
    /// Sync normally to the remote side.
    #[default]
    Upload,
    /// Keep content on this device only; remote side holds a reverse stub.
    DeviceOnly,
}

/// Effective placement of a path inside a TwoWay pair (`Zones.cs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Real file on both sides.
    Synced,
    /// Local side may hold a placeholder; new remote files arrive as placeholders.
    OnlineOnly,
    /// Content stays on this device only.
    LocalOnly,
}

/// Unified single-choice sync rule presented in Arke's `Sync Rules ▸` menu.
///
/// Collapses the underlying `(OnDevice, UploadPolicy)` axes into the three mutually-exclusive
/// real-world modes TinySync's planner actually executes (`Placement`), plus parent inheritance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncRuleChoice {
    /// Keep full files on both this device and the remote folder (`Keep` + `Upload`).
    KeepLocal,
    /// Store full files remotely; free up local disk space on demand (`OnlineOnly` + `Upload`).
    OnDemand,
    /// Keep on this device only; never upload file content to remote (`Keep` + `DeviceOnly`).
    LocalOnly,
    /// Follow the parent folder's rule (clears explicit overrides on this path).
    Inherit,
}

/// Where a resolved placeholder setting came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleOrigin {
    /// Pair default.
    PairDefault,
    /// Exact rule set directly on this item.
    SetHere,
    /// Wildcard glob matching at this item's depth.
    Pattern,
    /// Inherited from an ancestor folder path (e.g. `\Sim\Results`).
    Ancestor(String),
}

/// Resolved setting value with its inheritance explanation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRule<T> {
    /// Effective value.
    pub value: T,
    /// True when an exact rule was set directly on this path.
    pub explicit: bool,
    /// Rule origin for tooltips and submenu hints.
    pub origin: RuleOrigin,
}

/// One configured sync pair in `%APPDATA%\TinySync\config.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PairConfig {
    /// Pair GUID (hyphenated lowercase/uppercase).
    #[serde(default)]
    pub id: String,
    /// User-chosen display name.
    #[serde(default)]
    pub name: String,
    /// Local ("Left") root folder path.
    #[serde(default)]
    pub left: PathBuf,
    /// Remote/NAS ("Right") root folder path.
    #[serde(default)]
    pub right: PathBuf,
    /// Sync mode.
    #[serde(default)]
    pub mode: SyncMode,
    /// Exclusion filter patterns.
    #[serde(default)]
    pub filters: Vec<String>,
    /// Pair default for "On this device".
    #[serde(default)]
    pub default_on_device: OnDevice,
    /// Pair default for "Upload".
    #[serde(default)]
    pub default_upload: UploadPolicy,
    /// Patterns configured as `OnDevice::Keep`.
    #[serde(default)]
    pub keep_on_device: Vec<String>,
    /// Patterns configured as `OnDevice::OnlineOnly`.
    #[serde(default)]
    pub online_only: Vec<String>,
    /// Patterns configured as `UploadPolicy::Upload`.
    #[serde(default)]
    pub always_upload: Vec<String>,
    /// Patterns configured as `UploadPolicy::DeviceOnly`.
    #[serde(default)]
    pub local_only: Vec<String>,
    /// Legacy list migrated into `keep_on_device` + `always_upload`.
    #[serde(default)]
    pub keep_synced: Option<Vec<String>>,
    /// Whether local deletions wait for user confirmation before reaching Right.
    #[serde(default = "default_true")]
    pub confirm_deletes: bool,
    /// Modified-time tolerance in seconds (default 2.0).
    #[serde(default = "default_tolerance")]
    pub time_tolerance_seconds: f64,
}

const fn default_true() -> bool {
    true
}

const fn default_tolerance() -> f64 {
    2.0
}

impl PairConfig {
    /// Normalizes legacy `KeepSynced` patterns into `keep_on_device` and `always_upload`.
    pub fn migrate_legacy(&mut self) {
        if let Some(legacy) = self.keep_synced.take() {
            for pat in legacy {
                if !self
                    .keep_on_device
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&pat))
                {
                    self.keep_on_device.push(pat.clone());
                }
                if !self
                    .always_upload
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&pat))
                {
                    self.always_upload.push(pat);
                }
            }
        }
    }

    /// Whether any placeholder rule is active on this pair.
    pub fn uses_placeholders(&self) -> bool {
        self.mode == SyncMode::TwoWay
            && (self.default_on_device != OnDevice::Keep
                || self.default_upload != UploadPolicy::Upload
                || !self.online_only.is_empty()
                || !self.local_only.is_empty())
    }

    /// Normalized lowercase pair id.
    pub fn id_key(&self) -> String {
        self.id.trim().to_ascii_lowercase()
    }
}

/// Top-level `%APPDATA%\TinySync\config.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AppConfig {
    /// Configured folder pairs.
    #[serde(default)]
    pub pairs: Vec<PairConfig>,
    /// Whether global automatic sync is paused.
    #[serde(default)]
    pub pause_auto_sync: bool,
}

impl AppConfig {
    /// Parses `config.json` bytes and runs legacy migration on every pair.
    pub fn from_json_bytes(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        let mut cfg: Self = serde_json::from_slice(bytes).ok()?;
        for pair in &mut cfg.pairs {
            pair.migrate_legacy();
        }
        Some(cfg)
    }

    /// Finds the pair whose `Left` folder contains `path` (choosing the deepest `Left` if nested)
    /// and returns `(&PairConfig, relative_backslash_path)`.
    pub fn pair_for_left_path(&self, path: &Path) -> Option<(&PairConfig, String)> {
        let target_key = key(path);
        let mut best: Option<(&PairConfig, String)> = None;
        for pair in &self.pairs {
            if pair.left.as_os_str().is_empty() {
                continue;
            }
            let left_key = key(&pair.left);
            if left_key.is_empty() || !key_within(&target_key, &left_key) {
                continue;
            }
            let replace = best
                .as_ref()
                .is_none_or(|(_, prev_key)| left_key.len() > prev_key.len());
            if replace {
                best = Some((pair, left_key));
            }
        }
        let (pair, _) = best?;
        let rel = relative_subpath(&pair.left, path);
        Some((pair, rel))
    }

    /// Whether `path` is the exact `Left` root of any configured pair (used to guard root recycle).
    pub fn is_pair_left_root(&self, path: &Path) -> bool {
        let target_key = key(path);
        !target_key.is_empty() && self.pairs.iter().any(|p| key(&p.left) == target_key)
    }
}

fn relative_subpath(root: &Path, full: &Path) -> String {
    let root_comps: Vec<_> = root.components().collect();
    let full_comps: Vec<_> = full.components().collect();
    if full_comps.len() <= root_comps.len() {
        return String::new();
    }
    let mut out = String::new();
    for comp in &full_comps[root_comps.len()..] {
        let part = comp.as_os_str().to_string_lossy();
        if part.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\\');
        }
        out.push_str(&part);
    }
    out
}

/// Specificity-based placeholder rule resolver matching `TinySync.Core.ZoneMap` (`Zones.cs`).
#[derive(Clone, Debug)]
pub struct ZoneMap {
    active: bool,
    empty: bool,
    keep: PatternSet,
    online: PatternSet,
    upload: PatternSet,
    local_only: PatternSet,
    default_on_device: OnDevice,
    default_upload: UploadPolicy,
}

impl ZoneMap {
    /// Compiles rule lists for `pair`.
    pub fn new(pair: &PairConfig) -> Self {
        if pair.mode != SyncMode::TwoWay {
            return Self {
                active: false,
                empty: true,
                keep: PatternSet::default(),
                online: PatternSet::default(),
                upload: PatternSet::default(),
                local_only: PatternSet::default(),
                default_on_device: OnDevice::Keep,
                default_upload: UploadPolicy::Upload,
            };
        }
        Self {
            active: true,
            empty: !pair.uses_placeholders(),
            keep: PatternSet::new(&pair.keep_on_device),
            online: PatternSet::new(&pair.online_only),
            upload: PatternSet::new(&pair.always_upload),
            local_only: PatternSet::new(&pair.local_only),
            default_on_device: pair.default_on_device,
            default_upload: pair.default_upload,
        }
    }

    /// Resolves "On this device" and its inheritance source for `rel_path` (`""` = pair root).
    pub fn explain_on_device(&self, rel_path: &str) -> ResolvedRule<OnDevice> {
        if !self.active {
            return ResolvedRule {
                value: OnDevice::Keep,
                explicit: false,
                origin: RuleOrigin::PairDefault,
            };
        }
        resolve_axis(
            rel_path,
            &self.keep,
            &self.online,
            OnDevice::Keep,
            OnDevice::OnlineOnly,
            self.default_on_device,
        )
    }

    /// Resolves "Upload" and its inheritance source for `rel_path` (`""` = pair root).
    pub fn explain_upload(&self, rel_path: &str) -> ResolvedRule<UploadPolicy> {
        if !self.active {
            return ResolvedRule {
                value: UploadPolicy::Upload,
                explicit: false,
                origin: RuleOrigin::PairDefault,
            };
        }
        resolve_axis(
            rel_path,
            &self.upload,
            &self.local_only,
            UploadPolicy::Upload,
            UploadPolicy::DeviceOnly,
            self.default_upload,
        )
    }

    /// Effective placement of `rel_path` (`DeviceOnly` dominates `OnDevice`).
    pub fn placement_for(&self, rel_path: &str) -> Placement {
        if self.empty || is_stub_name(rel_path) {
            return Placement::Synced;
        }
        if self.explain_upload(rel_path).value == UploadPolicy::DeviceOnly {
            return Placement::LocalOnly;
        }
        if self.explain_on_device(rel_path).value == OnDevice::OnlineOnly {
            Placement::OnlineOnly
        } else {
            Placement::Synced
        }
    }

    /// Effective user-facing mode (`KeepLocal`, `OnDemand`, or `LocalOnly`) for `rel_path`.
    pub fn effective_choice(&self, rel_path: &str) -> SyncRuleChoice {
        if self.explain_upload(rel_path).value == UploadPolicy::DeviceOnly {
            SyncRuleChoice::LocalOnly
        } else if self.explain_on_device(rel_path).value == OnDevice::OnlineOnly {
            SyncRuleChoice::OnDemand
        } else {
            SyncRuleChoice::KeepLocal
        }
    }

    /// Menu radio selection for `rel_path`: `Inherit` when neither axis is set explicitly on this
    /// exact item, otherwise its explicit mode.
    pub fn explicit_choice(&self, rel_path: &str) -> SyncRuleChoice {
        let on_dev = self.explain_on_device(rel_path);
        let up = self.explain_upload(rel_path);
        if !on_dev.explicit && !up.explicit {
            SyncRuleChoice::Inherit
        } else {
            self.effective_choice(rel_path)
        }
    }
}

fn resolve_axis<T: Copy>(
    rel_path: &str,
    safe: &PatternSet,
    other: &PatternSet,
    safe_val: T,
    other_val: T,
    fallback: T,
) -> ResolvedRule<T> {
    let norm = normalize_rel(rel_path);
    if norm.is_empty() {
        return ResolvedRule {
            value: fallback,
            explicit: false,
            origin: RuleOrigin::PairDefault,
        };
    }
    let a = safe.best_match(&norm);
    let b = other.best_match(&norm);
    let use_other = match (a, b) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(ma), Some(mb)) => mb.0 > ma.0 || (mb.0 == ma.0 && mb.1 && !ma.1),
    };
    let win = if use_other { b } else { a };
    let Some((win_depth, win_exact)) = win else {
        return ResolvedRule {
            value: fallback,
            explicit: false,
            origin: RuleOrigin::PairDefault,
        };
    };
    let value = if use_other { other_val } else { safe_val };
    let parts: Vec<&str> = norm.split('\\').collect();
    if win_depth == parts.len() {
        ResolvedRule {
            value,
            explicit: win_exact,
            origin: if win_exact {
                RuleOrigin::SetHere
            } else {
                RuleOrigin::Pattern
            },
        }
    } else {
        let ancestor = format!("\\{}", parts[..win_depth].join("\\"));
        ResolvedRule {
            value,
            explicit: false,
            origin: RuleOrigin::Ancestor(ancestor),
        }
    }
}

fn normalize_rel(rel: &str) -> String {
    rel.trim().replace('/', "\\").trim_matches('\\').to_owned()
}

#[derive(Clone, Debug, Default)]
struct PatternSet {
    name_patterns: Vec<(String, bool)>,
    path_patterns: Vec<(String, bool)>,
}

impl PatternSet {
    fn new(raw_patterns: &[String]) -> Self {
        let mut set = Self::default();
        for raw in raw_patterns {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let anchored = trimmed.starts_with('/') || trimmed.starts_with('\\');
            let cleaned = trimmed.trim_start_matches(['/', '\\']).replace('/', "\\");
            if cleaned.is_empty() {
                continue;
            }
            let exact = !cleaned.contains(['*', '?']);
            let lower = cleaned.to_lowercase();
            if !anchored && !lower.contains('\\') {
                set.name_patterns.push((lower, exact));
            } else {
                set.path_patterns.push((lower, exact));
            }
        }
        set
    }

    fn best_match(&self, normalized_rel: &str) -> Option<(usize, bool)> {
        if normalized_rel.is_empty() {
            return None;
        }
        let lower = normalized_rel.to_lowercase();
        let parts: Vec<&str> = lower.split('\\').collect();
        for depth in (1..=parts.len()).rev() {
            let mut exact: Option<bool> = None;
            let segment = parts[depth - 1];
            for (pat, is_exact) in &self.name_patterns {
                if glob_match(pat, segment) {
                    exact = Some(exact.unwrap_or(false) || *is_exact);
                }
            }
            if !self.path_patterns.is_empty() {
                let prefix = parts[..depth].join("\\");
                for (pat, is_exact) in &self.path_patterns {
                    if glob_match(pat, &prefix) {
                        exact = Some(exact.unwrap_or(false) || *is_exact);
                    }
                }
            }
            if let Some(is_exact) = exact {
                return Some((depth, is_exact));
            }
        }
        None
    }
}

/// Case-pre-lowered glob matcher supporting `*` (non-separator), `?` (one non-separator),
/// `**` (any chars including `\`), and `**\` (zero or more directories), matching `PathFilter.cs`.
fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_chars(&p, &t)
}

fn glob_chars(mut p: &[char], mut t: &[char]) -> bool {
    while !p.is_empty() {
        if p[0] == '*' {
            if p.get(1) == Some(&'*') {
                if p.get(2) == Some(&'\\') {
                    // `**\` matches zero directories or any prefix ending at `\`.
                    let rest = &p[3..];
                    if glob_chars(rest, t) {
                        return true;
                    }
                    for i in 0..t.len() {
                        if t[i] == '\\' && glob_chars(rest, &t[i + 1..]) {
                            return true;
                        }
                    }
                    return false;
                }
                // `**` matches any characters including separators.
                let rest = &p[2..];
                for i in 0..=t.len() {
                    if glob_chars(rest, &t[i..]) {
                        return true;
                    }
                }
                return false;
            }
            // Single `*`: matches zero or more non-separator chars.
            let rest = &p[1..];
            let mut i = 0;
            loop {
                if glob_chars(rest, &t[i..]) {
                    return true;
                }
                if i >= t.len() || t[i] == '\\' {
                    break;
                }
                i += 1;
            }
            return false;
        }
        if t.is_empty() {
            return false;
        }
        if p[0] == '?' {
            if t[0] == '\\' {
                return false;
            }
            p = &p[1..];
            t = &t[1..];
        } else if p[0] == t[0] {
            p = &p[1..];
            t = &t[1..];
        } else {
            return false;
        }
    }
    t.is_empty()
}

// ───────────────────────── Status Summary & RPC Models ─────────────────────────

/// One withheld local deletion waiting for user confirmation (`DESIGN §13.5`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PendingDelete {
    /// Relative path from the pair root.
    #[serde(default)]
    pub rel_path: String,
    /// Whether the deleted entry was a directory.
    #[serde(default)]
    pub is_dir: bool,
    /// Size in bytes (0 for directories).
    #[serde(default)]
    pub size: u64,
    /// Whether the deleted entry was an online-only placeholder.
    #[serde(default)]
    pub placeholder: bool,
}

/// Top-most folder or standalone file row for the pending-deletions review dialog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PendingDeleteGroup {
    /// Relative path of the deleted folder or file.
    #[serde(default)]
    pub rel_path: String,
    /// True if this row covers a whole deleted folder subtree.
    #[serde(default)]
    pub is_dir: bool,
    /// Number of files inside.
    #[serde(default)]
    pub files: usize,
    /// Total bytes across those files.
    #[serde(default)]
    pub bytes: u64,
    /// How many of those files were placeholders.
    #[serde(default)]
    pub placeholders: usize,
}

/// One unresolved KeepBoth conflict copy on the local root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ConflictSummaryItem {
    /// Relative path of `name (conflict yyyy-MM-dd HHmmss MACHINE).ext`.
    #[serde(default)]
    pub conflict_rel_path: String,
    /// Relative path of the main file `name.ext`.
    #[serde(default)]
    pub original_rel_path: String,
    /// Machine name that created the conflict copy.
    #[serde(default)]
    pub machine: String,
    /// Timestamp string of the conflict suffix.
    #[serde(default)]
    pub stamp_local: String,
    /// Conflict copy size in bytes.
    #[serde(default)]
    pub conflict_size: u64,
    /// Conflict copy UTC ticks (100ns intervals since 0001-01-01).
    #[serde(default)]
    pub conflict_mtime_utc_ticks: i64,
    /// Current main file size in bytes, if still present.
    #[serde(default)]
    pub original_size: Option<u64>,
    /// Current main file UTC ticks, if still present.
    #[serde(default)]
    pub original_mtime_utc_ticks: Option<i64>,
}

/// One item that failed or was skipped during the latest run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct FailedItemSummary {
    /// Relative path inside the pair.
    #[serde(default)]
    pub rel_path: String,
    /// Diagnostic reason from the engine.
    #[serde(default)]
    pub message: String,
}

/// Safety-brake pause details when mass deletions were intercepted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SafetyBrakeSummary {
    /// Human-readable reasons why the brake tripped.
    #[serde(default)]
    pub reasons: Vec<String>,
    /// Planned unconfirmed deletions on Left.
    #[serde(default)]
    pub planned_deletes_left: usize,
    /// Planned unconfirmed deletions on Right.
    #[serde(default)]
    pub planned_deletes_right: usize,
}

/// Lightweight per-pair summary persisted at `%LOCALAPPDATA%\TinySync\state\<pairId>.summary.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PairStatusSummary {
    /// Pair GUID.
    #[serde(default)]
    pub pair_id: String,
    /// Latest run status (`UpToDate`, `CompletedWithErrors`, `SafetyBrake`, `NeedsAttention`, `Offline`, ...).
    #[serde(default)]
    pub last_status: String,
    /// Message attached to the latest run.
    #[serde(default)]
    pub last_message: String,
    /// ISO-8601 timestamp of the latest clean `UpToDate` run.
    #[serde(default)]
    pub last_success_utc: Option<String>,
    /// ISO-8601 timestamp when this summary was written.
    #[serde(default)]
    pub updated_utc: Option<String>,
    /// True when placeholder rule edits paused automatic sync for this pair.
    #[serde(default)]
    pub auto_held: bool,
    /// Raw withheld local deletions.
    #[serde(default)]
    pub pending_deletes: Vec<PendingDelete>,
    /// Folder-grouped withheld deletions for review dialogs.
    #[serde(default)]
    pub pending_delete_groups: Vec<PendingDeleteGroup>,
    /// Unresolved KeepBoth conflict copies.
    #[serde(default)]
    pub conflicts: Vec<ConflictSummaryItem>,
    /// Per-item errors or skips from the latest run.
    #[serde(default)]
    pub failed_items: Vec<FailedItemSummary>,
    /// Present when `last_status == "SafetyBrake"`.
    #[serde(default)]
    pub safety_brake: Option<SafetyBrakeSummary>,
}

impl PairStatusSummary {
    /// Parses `<pairId>.summary.json` bytes.
    pub fn from_json_bytes(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        serde_json::from_slice(bytes).ok()
    }

    /// Parsed [`SystemTime`] of `last_success_utc`.
    pub fn last_success_time(&self) -> Option<SystemTime> {
        self.last_success_utc
            .as_deref()
            .and_then(parse_iso_timestamp)
    }
}

/// Discovered TinySync binary locations persisted at `%LOCALAPPDATA%\TinySync\install.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct InstallInfo {
    /// Path to `TinySync.exe` (`WinExe`, supports `--oneshot-rpc` and `--minimized`).
    #[serde(default)]
    pub app_exe_path: Option<PathBuf>,
    /// Path to `tinysync.exe` CLI.
    #[serde(default)]
    pub cli_exe_path: Option<PathBuf>,
}

/// Live progress payload streamed by TinySync over IPC or `--oneshot-rpc`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SyncProgressDto {
    /// Current engine phase (`Preparing`, `Scanning`, `Comparing`, `Planning`, `Copying`, ...).
    #[serde(default)]
    pub phase: String,
    /// Total planned I/O actions.
    #[serde(default)]
    pub total_actions: usize,
    /// Completed I/O actions.
    #[serde(default)]
    pub done_actions: usize,
    /// Failed I/O actions so far.
    #[serde(default)]
    pub failed_actions: usize,
    /// Total bytes to transfer.
    #[serde(default)]
    pub total_bytes: u64,
    /// Bytes transferred so far.
    #[serde(default)]
    pub done_bytes: u64,
    /// Relative path currently being copied.
    #[serde(default)]
    pub current_path: Option<String>,
    /// Sliding-window throughput in bytes per second.
    #[serde(default)]
    pub bytes_per_second: f64,
}

/// One planned action returned by `preview` RPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RpcPlanActionDto {
    /// Action kind (`CopyFile`, `Dehydrate`, `WriteStub`, `DeleteFile`, `MoveFile`, ...).
    #[serde(default)]
    pub kind: String,
    /// Source side (`Left` or `Right`).
    #[serde(default)]
    pub source_side: Option<String>,
    /// Target side (`Left` or `Right`).
    #[serde(default)]
    pub target_side: Option<String>,
    /// Relative path inside the pair.
    #[serde(default)]
    pub rel_path: String,
    /// Destination relative path for moves/renames.
    #[serde(default)]
    pub to_rel_path: Option<String>,
    /// Directory flag.
    #[serde(default)]
    pub is_dir: bool,
    /// Expected byte count.
    #[serde(default)]
    pub size: u64,
    /// Planner explanation.
    #[serde(default)]
    pub reason: String,
}

/// Plan issue returned by `preview` RPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RpcPlanIssueDto {
    /// Relative path with an issue.
    #[serde(default)]
    pub rel_path: String,
    /// Issue description.
    #[serde(default)]
    pub message: String,
}

/// Full plan preview payload from `preview` RPC.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RpcPreviewDto {
    /// Analysis status (`Ready`, `UpToDate`, `Offline`, `NeedsAttention`, `Busy`).
    #[serde(default)]
    pub status: String,
    /// Analysis message.
    #[serde(default)]
    pub message: String,
    /// Total bytes to download from Right to Left.
    #[serde(default)]
    pub bytes_to_left: u64,
    /// Total bytes to upload from Left to Right.
    #[serde(default)]
    pub bytes_to_right: u64,
    /// Planned I/O actions.
    #[serde(default)]
    pub actions: Vec<RpcPlanActionDto>,
    /// Withheld deletion groups.
    #[serde(default)]
    pub pending_delete_groups: Vec<PendingDeleteGroup>,
    /// Planner issues.
    #[serde(default)]
    pub issues: Vec<RpcPlanIssueDto>,
    /// Whether the safety brake tripped on this plan.
    #[serde(default)]
    pub brake_tripped: bool,
    /// Safety brake reasons.
    #[serde(default)]
    pub brake_reasons: Vec<String>,
}

/// Live state of one pair when `TinySync.App` is running.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RpcPairLiveStateDto {
    /// Pair GUID.
    #[serde(default)]
    pub pair_id: String,
    /// Whether a job is actively running right now.
    #[serde(default)]
    pub running: bool,
    /// Whether a job is queued.
    #[serde(default)]
    pub queued: bool,
    /// Whether rule edits are holding automatic sync.
    #[serde(default)]
    pub auto_held: bool,
    /// Latest status string.
    #[serde(default)]
    pub last_status: Option<String>,
    /// Latest clean sync ISO-8601 timestamp.
    #[serde(default)]
    pub last_success_utc: Option<String>,
    /// Latest diagnostic message.
    #[serde(default)]
    pub message: String,
    /// Live progress while `running` is true.
    #[serde(default)]
    pub progress: Option<SyncProgressDto>,
}

/// Conflict resolution choice sent in `resolve_conflict` RPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RpcConflictResolution {
    /// Relative path of the conflict copy.
    pub conflict_rel_path: String,
    /// `"KeepCurrent"`, `"KeepConflictCopy"`, or `"KeepBoth"`.
    pub choice: String,
}

/// Outbound JSON-RPC request line to Named Pipe or `--oneshot-rpc`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RpcRequest {
    /// Caller correlation id.
    pub id: String,
    /// Command (`get_state`, `subscribe`, `set_rule`, `resume_auto_sync`, `preview`, `sync`, `cancel`, `resolve_conflict`).
    pub cmd: String,
    /// Target pair GUID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pair_id: Option<String>,
    /// Target relative paths for `set_rule`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_paths: Option<Vec<String>>,
    /// `"on_device"` or `"upload"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axis: Option<String>,
    /// `"keep"`, `"online_only"`, `"upload"`, `"device_only"`, or `"inherit"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Bypass safety brake on `sync`.
    #[serde(default)]
    pub force: bool,
    /// Re-adopt folder markers on `sync`.
    #[serde(default)]
    pub adopt_roots: bool,
    /// Relative paths to hydrate once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download: Option<Vec<String>>,
    /// Relative paths to dehydrate once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_up: Option<Vec<String>>,
    /// Relative paths whose withheld deletions are confirmed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm_deletes: Option<Vec<String>>,
    /// Relative paths whose withheld deletions should be restored locally.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_deletes: Option<Vec<String>>,
    /// Relative paths to set as `KeepOnDevice` before running `sync`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_on_device: Option<Vec<String>>,
    /// Conflict resolution items for `resolve_conflict`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolutions: Option<Vec<RpcConflictResolution>>,
    /// Whether `resolve_conflict` should immediately sync the outcome.
    #[serde(default = "default_true")]
    pub sync_after: bool,
}

/// Inbound JSON-RPC envelope line from Named Pipe or `--oneshot-rpc`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RpcEnvelope {
    /// `"progress"`, `"result"`, or `"state_changed"`.
    #[serde(default)]
    pub event: String,
    /// Correlation id.
    #[serde(default)]
    pub id: String,
    /// Whether the operation succeeded.
    #[serde(default)]
    pub ok: bool,
    /// Error message when `!ok`.
    #[serde(default)]
    pub error: Option<String>,
    /// Pair GUID.
    #[serde(default)]
    pub pair_id: Option<String>,
    /// Progress update when `event == "progress"`.
    #[serde(default)]
    pub progress: Option<SyncProgressDto>,
    /// Final sync/analyze status string.
    #[serde(default)]
    pub status: Option<String>,
    /// Engine message.
    #[serde(default)]
    pub message: Option<String>,
    /// Number of copied files.
    #[serde(default)]
    pub copied: usize,
    /// Number of deleted items.
    #[serde(default)]
    pub deleted: usize,
    /// Number of failed items.
    #[serde(default)]
    pub failed: usize,
    /// Number of conflicts encountered.
    #[serde(default)]
    pub conflicts: usize,
    /// Plan preview payload when answering `preview`.
    #[serde(default)]
    pub preview: Option<RpcPreviewDto>,
    /// Live state snapshot of all registered pairs.
    #[serde(default)]
    pub pairs: Option<Vec<RpcPairLiveStateDto>>,
}

/// Converts .NET `DateTime.UtcTicks` (100-ns ticks since `0001-01-01T00:00:00Z`) to [`SystemTime`].
pub fn system_time_from_dotnet_ticks(ticks: i64) -> Option<SystemTime> {
    const UNIX_EPOCH_DOTNET_TICKS: i64 = 621_355_968_000_000_000;
    const TICKS_PER_SEC: i64 = 10_000_000;
    if ticks <= 0 {
        return None;
    }
    let delta = ticks - UNIX_EPOCH_DOTNET_TICKS;
    if delta >= 0 {
        let secs = (delta / TICKS_PER_SEC).cast_unsigned();
        let nanos = ((delta % TICKS_PER_SEC) * 100).cast_unsigned() as u32;
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
    } else {
        let abs = delta.unsigned_abs();
        let secs = abs / (TICKS_PER_SEC as u64);
        let nanos = ((abs % (TICKS_PER_SEC as u64)) * 100) as u32;
        SystemTime::UNIX_EPOCH.checked_sub(Duration::new(secs, nanos))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeFs;

    #[test]
    fn stub_suffix_stripping_is_case_insensitive_and_requires_stem() {
        assert_eq!(
            strip_stub_suffix("model.mph.tinysync-placeholder"),
            Some("model.mph")
        );
        assert_eq!(
            strip_stub_suffix("Report.PDF.TINYSYNC-PLACEHOLDER"),
            Some("Report.PDF")
        );
        assert_eq!(strip_stub_suffix(".tinysync-placeholder"), None);
        assert_eq!(strip_stub_suffix("normal.pdf"), None);
    }

    #[test]
    fn parse_stub_and_enrich_folds_stale_stub_when_real_file_exists() {
        let fs = FakeFs::new();
        let dir = Path::new(r"D:\Docs");
        let stub_a = Entry::new(
            "sim.mph.tinysync-placeholder",
            EntryKind::File,
            240,
            None,
            0,
        );
        let stub_b = Entry::new(
            "kept.pdf.tinysync-placeholder",
            EntryKind::File,
            240,
            None,
            0,
        );
        let real_b = Entry::new("kept.pdf", EntryKind::File, 4096, None, 0);
        let fake_stub = Entry::new(
            "manual.txt.tinysync-placeholder",
            EntryKind::File,
            12,
            None,
            0,
        );

        fs.insert_dir(
            dir,
            vec![
                stub_a.clone(),
                stub_b.clone(),
                real_b.clone(),
                fake_stub.clone(),
            ],
        );
        fs.set_content(
            r"D:\Docs\sim.mph.tinysync-placeholder",
            br#"{"TinySyncPlaceholder":1,"Name":"sim.mph","Size":8589934592,"ModifiedUtc":"2026-05-01T10:20:30Z","ContentPath":"\\\\nas\\share\\sim.mph","RelPath":"sim.mph","PairId":"11111111-2222-3333-4444-555555555555","Machine":"NAS"}"#.to_vec(),
        );
        fs.set_content(
            r"D:\Docs\kept.pdf.tinysync-placeholder",
            br#"{"TinySyncPlaceholder":1,"Name":"kept.pdf","Size":4096,"ModifiedUtc":"2026-05-01T10:20:30Z","ContentPath":"\\\\nas\\share\\kept.pdf"}"#.to_vec(),
        );
        fs.set_content(
            r"D:\Docs\manual.txt.tinysync-placeholder",
            b"not json".to_vec(),
        );

        let mut list = vec![stub_a, stub_b, real_b, fake_stub];
        enrich_entries(&*fs, dir, &mut list);

        assert_eq!(
            list.len(),
            3,
            "stale stub beside real kept.pdf must fold away"
        );
        assert_eq!(list[0].shown_name(), "sim.mph");
        assert_eq!(list[0].size, 8_589_934_592);
        assert_eq!(list[0].extension(), "mph");
        assert!(list[0].placeholder.is_some());

        assert_eq!(list[1].shown_name(), "kept.pdf");
        assert!(list[1].placeholder.is_none());

        assert_eq!(
            list[2].shown_name(),
            "manual.txt.tinysync-placeholder",
            "unmanaged file keeps its literal name"
        );
        assert!(!list[2].is_tinysync_stub());
    }

    #[test]
    fn zone_map_specificity_matches_tinysync_rules() {
        let pair = PairConfig {
            id: "11111111-2222-3333-4444-555555555555".into(),
            name: "Sim".into(),
            left: PathBuf::from(r"D:\Sim"),
            right: PathBuf::from(r"\\nas\sim"),
            mode: SyncMode::TwoWay,
            default_on_device: OnDevice::OnlineOnly,
            default_upload: UploadPolicy::Upload,
            keep_on_device: vec![r"\Docs".into(), r"\Results\important.mph".into()],
            online_only: vec![r"\Docs\Archive".into(), "*.mph".into()],
            local_only: vec![r"\Scratch".into()],
            ..PairConfig::default()
        };
        let zones = ZoneMap::new(&pair);

        // Deeper folder rule beats shallower folder rule.
        assert_eq!(
            zones.explain_on_device(r"Docs\readme.md").value,
            OnDevice::Keep
        );
        assert_eq!(
            zones.explain_on_device(r"Docs\Archive\old.md").value,
            OnDevice::OnlineOnly
        );
        // Exact rule at same depth beats glob `*.mph`.
        let imp = zones.explain_on_device(r"Results\important.mph");
        assert_eq!(imp.value, OnDevice::Keep);
        assert!(imp.explicit);
        assert_eq!(imp.origin, RuleOrigin::SetHere);
        // Glob matches other `.mph` files.
        assert_eq!(
            zones.explain_on_device(r"Results\run2.mph").value,
            OnDevice::OnlineOnly
        );
        // DeviceOnly dominates placement.
        assert_eq!(
            zones.placement_for(r"Scratch\temp.bin"),
            Placement::LocalOnly
        );
    }
}
