use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use interprocess::local_socket::{
    GenericNamespaced, ListenerOptions, Stream, ToNsName, prelude::*,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

mod desktop;
pub use desktop::{
    Display, displays, dpi_awareness, set_startup, should_auto_register_startup, startup_enabled,
};
pub mod cursor;
pub use cursor::{CURSOR_COLOR_PRESETS, CursorEffectKind, CursorSettings, OverlayScope};
pub mod diagnostics;
pub mod effects;
pub mod playback_cache;
pub mod shaders;
pub mod storage;
pub mod updater;

pub const PIPE_NAME: &str = "nivox_ipc";
pub const ALL_DISPLAYS: &str = "";
pub const RESUME_MESSAGE: &str = "Wallpaper playing";
pub const MIN_ROTATION_SECS: u64 = 10;
pub const MAX_ROTATION_SECS: u64 = 7 * 24 * 3600;
pub const DEFAULT_ROTATION_SECS: u64 = 1800;
pub const MIN_BRIGHTNESS: f32 = 0.10;
pub const MAX_BRIGHTNESS: f32 = 2.00;
pub const DEFAULT_BRIGHTNESS: f32 = 1.00;

pub fn sanitize_brightness(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS)
    } else {
        DEFAULT_BRIGHTNESS
    }
}

fn default_brightness() -> f32 {
    DEFAULT_BRIGHTNESS
}

fn deserialize_proxy_paths<'de, D>(deserializer: D) -> std::result::Result<Vec<PathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ProxyPathCompat {
        Null,
        One(PathBuf),
        Many(Vec<PathBuf>),
    }
    match Option::<ProxyPathCompat>::deserialize(deserializer)? {
        None | Some(ProxyPathCompat::Null) => Ok(Vec::new()),
        Some(ProxyPathCompat::One(p)) => Ok(if p.as_os_str().is_empty() {
            Vec::new()
        } else {
            vec![p]
        }),
        Some(ProxyPathCompat::Many(v)) => Ok(v
            .into_iter()
            .filter(|p| !p.as_os_str().is_empty())
            .collect()),
    }
}
const MAX_MESSAGE: u64 = 2 * 1024 * 1024;
const REMOVED_STARTER_WALLPAPERS: [&str; 11] = [
    "cyber_grid",
    "aurora_borealis",
    "rain_on_glass",
    "synthwave_drive",
    "starfield",
    "pixel-cat-neighbourhood",
    "painted-little-things",
    "windowlight",
    "anime_multiverse",
    "nebula_drift",
    "synthwave_grid",
];

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum Fps {
    #[default]
    Auto,
    Thirty,
    Sixty,
}

impl Fps {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Thirty, Self::Sixty];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Thirty => "30 FPS",
            Self::Sixty => "60 FPS",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum Scaling {
    #[default]
    Fill,
    Fit,
    Stretch,
    Span,
}

impl Scaling {
    pub const ALL: [Self; 4] = [Self::Fill, Self::Fit, Self::Stretch, Self::Span];

    pub fn label(self) -> &'static str {
        match self {
            Self::Fill => "Fill",
            Self::Fit => "Fit",
            Self::Stretch => "Stretch",
            Self::Span => "Span",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum ShaderScale {
    #[default]
    Low,
    Balanced,
    Native,
}

impl ShaderScale {
    pub const ALL: [Self; 3] = [Self::Low, Self::Balanced, Self::Native];

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low (0.5x)",
            Self::Balanced => "Balanced (0.75x)",
            Self::Native => "Native (1.0x)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Low => "0.5x",
            Self::Balanced => "0.75x",
            Self::Native => "1.0x",
        }
    }

    pub fn factor(self) -> f32 {
        match self {
            Self::Low => 0.5,
            Self::Balanced => 0.75,
            Self::Native => 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Kind {
    Builtin,
    Wgsl,
    Hlsl,
    Mp4,
    Webm,
    Mkv,
    Web,
}

impl Kind {
    pub fn from_path(path: &Path) -> Result<Self> {
        Ok(
            match path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str()
            {
                "wgsl" => Self::Wgsl,
                "hlsl" => Self::Hlsl,
                "mp4" => Self::Mp4,
                "webm" => Self::Webm,
                "mkv" => Self::Mkv,
                "html" | "htm" => Self::Web,
                _ => bail!("Choose an MP4, WebM, MKV, WGSL, HLSL, or HTML file."),
            },
        )
    }

    pub fn shader(self) -> bool {
        matches!(self, Self::Wgsl | Self::Hlsl)
    }

    pub fn video(self) -> bool {
        matches!(self, Self::Mp4 | Self::Webm | Self::Mkv)
    }

    pub fn web(self) -> bool {
        matches!(self, Self::Web)
    }

    pub fn builtin(self) -> bool {
        matches!(self, Self::Builtin)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Builtin => "Built-in",
            Self::Wgsl => "WGSL",
            Self::Hlsl => "HLSL",
            Self::Mp4 => "MP4",
            Self::Webm => "WebM",
            Self::Mkv => "MKV",
            Self::Web => "Web",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LivelyMeta {
    pub entry: PathBuf,
    pub title: Option<String>,
    pub thumbnail: Option<PathBuf>,
}

const INFO_JSON_NAMES: [&str; 2] = ["NivoxInfo.json", "LivelyInfo.json"];
const PROPS_JSON_NAMES: [&str; 2] = ["NivoxProperties.json", "LivelyProperties.json"];

pub fn is_web_info_filename(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| INFO_JSON_NAMES.iter().any(|k| n.eq_ignore_ascii_case(k)))
}

pub fn find_web_info_file(folder: &Path) -> Option<PathBuf> {
    INFO_JSON_NAMES
        .iter()
        .map(|name| folder.join(name))
        .find(|p| p.is_file())
}

pub fn find_web_props_file(folder: &Path) -> Option<PathBuf> {
    PROPS_JSON_NAMES
        .iter()
        .map(|name| folder.join(name))
        .find(|p| p.is_file())
}

/// Resolve a Lively/Nivox web folder, `NivoxInfo.json`/`LivelyInfo.json`, or `.html`/`.htm` file
/// into its validated local entry HTML file and optional metadata (`Title`, thumbnail).
pub fn resolve_lively_source(path: &Path) -> Result<LivelyMeta> {
    const MAX_LIVELY_JSON_BYTES: u64 = 512 * 1024;
    let (folder, info_path, explicit_entry) = if path.is_dir() {
        (
            path.to_path_buf(),
            find_web_info_file(path),
            None::<PathBuf>,
        )
    } else if is_web_info_filename(path) {
        let validated_info = validate_local_file(path, Some(MAX_LIVELY_JSON_BYTES))?;
        let folder = validated_info
            .parent()
            .context("Info JSON must reside inside a folder")?
            .to_path_buf();
        (folder, Some(validated_info), None)
    } else {
        let validated_entry = validate_local_file(path, Some(32 * 1024 * 1024))?;
        if Kind::from_path(&validated_entry)? != Kind::Web {
            bail!("Not a Web/HTML wallpaper");
        }
        let folder = validated_entry
            .parent()
            .context("HTML file must reside inside a folder")?
            .to_path_buf();
        (
            folder.clone(),
            find_web_info_file(&folder),
            Some(validated_entry),
        )
    };

    let folder_canon = regular_path(
        &fs::canonicalize(&folder)
            .with_context(|| format!("Cannot inspect wallpaper folder: {}", folder.display()))?,
    );
    let resolve_child = |rel: &str, max_bytes: u64| -> Option<PathBuf> {
        let trimmed = rel.trim();
        if trimmed.is_empty()
            || trimmed.contains("://")
            || trimmed.contains('\0')
            || trimmed.starts_with('/')
            || trimmed.starts_with('\\')
        {
            return None;
        }
        let rel_path = Path::new(trimmed);
        if rel_path.is_absolute()
            || rel_path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::Prefix(_) | Component::RootDir
                )
            })
        {
            return None;
        }
        let candidate = folder_canon.join(rel_path);
        let validated = validate_local_file(&candidate, Some(max_bytes)).ok()?;
        let norm_valid = regular_path(&validated);
        norm_valid.starts_with(&folder_canon).then_some(norm_valid)
    };

    let mut title = None;
    let mut entry = explicit_entry;
    let mut thumbnail = None;

    if let Some(info_file) = info_path
        && let Ok(valid_info) = validate_local_file(&info_file, Some(MAX_LIVELY_JSON_BYTES))
        && let Ok(raw) = fs::read_to_string(&valid_info)
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        if let Some(t) = json.get("Title").and_then(|v| v.as_str()) {
            let trimmed: String = t.trim().chars().take(100).collect();
            if !trimmed.is_empty() {
                title = Some(trimmed);
            }
        }
        if entry.is_none()
            && let Some(file_name) = json.get("FileName").and_then(|v| v.as_str())
            && let Some(found) = resolve_child(file_name, 32 * 1024 * 1024)
            && Kind::from_path(&found).is_ok_and(Kind::web)
        {
            entry = Some(found);
        }
        for key in ["Thumbnail", "Preview", "Banner"] {
            if let Some(rel) = json.get(key).and_then(|v| v.as_str())
                && let Some(found) = resolve_child(rel, 16 * 1024 * 1024)
            {
                thumbnail = Some(found);
                break;
            }
        }
    }

    if entry.is_none() {
        entry = resolve_child("index.html", 32 * 1024 * 1024)
            .or_else(|| resolve_child("index.htm", 32 * 1024 * 1024));
    }
    let entry = entry.context("Web wallpaper needs a local index.html or LivelyInfo.json entry")?;
    if thumbnail.is_none() {
        for fallback in [
            "thumbnail.jpg",
            "thumbnail.png",
            "preview.gif",
            "banner.jpg",
            "banner.png",
        ] {
            if let Some(found) = resolve_child(fallback, 16 * 1024 * 1024) {
                thumbnail = Some(found);
                break;
            }
        }
    }
    Ok(LivelyMeta {
        entry,
        title,
        thumbnail,
    })
}

pub type WebPropertyMap = BTreeMap<String, serde_json::Value>;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum LivelyControlKind {
    Label,
    Slider { min: f64, max: f64, step: f64 },
    Checkbox,
    Dropdown { items: Vec<String> },
    Color,
    Textbox,
    Button,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LivelyPropertySchema {
    pub key: String,
    pub label: String,
    pub help: Option<String>,
    pub kind: LivelyControlKind,
    pub default_value: serde_json::Value,
}

/// Parse `#RRGGBB` or `RRGGBB` hex string into `[r, g, b]`.
pub fn parse_hex_rgb(raw: &str) -> Option<[u8; 3]> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

pub fn format_hex_rgb(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

pub fn is_valid_web_property_value(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::Bool(_) => true,
        serde_json::Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
        serde_json::Value::String(s) => s.chars().count() <= 512 && !s.contains('\0'),
        _ => false,
    }
}

fn read_ordered_lively_entries(entry_path: &Path) -> Vec<(String, serde_json::Value)> {
    struct OrderedMap(Vec<(String, serde_json::Value)>);
    impl<'de> serde::Deserialize<'de> for OrderedMap {
        fn deserialize<D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            struct MapVisitor;
            impl<'de> serde::de::Visitor<'de> for MapVisitor {
                type Value = OrderedMap;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a LivelyProperties JSON object")
                }
                fn visit_map<M: serde::de::MapAccess<'de>>(
                    self,
                    mut access: M,
                ) -> std::result::Result<OrderedMap, M::Error> {
                    let mut entries = Vec::new();
                    while let Some((k, v)) = access.next_entry::<String, serde_json::Value>()? {
                        if entries.len() < 256 {
                            entries.push((k, v));
                        }
                    }
                    Ok(OrderedMap(entries))
                }
            }
            deserializer.deserialize_map(MapVisitor)
        }
    }

    const MAX_PROPS_BYTES: u64 = 512 * 1024;
    let Some(folder) = entry_path.parent() else {
        return Vec::new();
    };
    let Some(props_path) = find_web_props_file(folder) else {
        return Vec::new();
    };
    let Ok(valid) = validate_local_file(&props_path, Some(MAX_PROPS_BYTES)) else {
        return Vec::new();
    };
    let Ok(raw) = fs::read_to_string(&valid) else {
        return Vec::new();
    };
    serde_json::from_str::<OrderedMap>(&raw)
        .map(|m| m.0)
        .unwrap_or_default()
}

/// Read the ordered dynamic UI schema from sibling `LivelyProperties.json`.
pub fn read_lively_property_schema(entry_path: &Path) -> Vec<LivelyPropertySchema> {
    let entries = read_ordered_lively_entries(entry_path);
    let mut out = Vec::with_capacity(entries.len());
    for (key, def) in entries {
        if key.is_empty() || key.chars().count() > 128 {
            continue;
        }
        let Some(obj) = def.as_object() else {
            continue;
        };
        let prop_type = obj
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let help = obj
            .get("help")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let text = obj
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let val = obj.get("value").cloned().unwrap_or(serde_json::Value::Null);

        let kind = match prop_type.as_str() {
            "label" => LivelyControlKind::Label,
            "slider" => {
                let min = obj.get("min").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let max = obj.get("max").and_then(|v| v.as_f64()).unwrap_or(100.0);
                let step = obj
                    .get("step")
                    .and_then(|v| v.as_f64())
                    .filter(|s| *s > 0.0 && s.is_finite())
                    .unwrap_or(1.0);
                let (min, max) = if min.is_finite() && max.is_finite() && max > min {
                    (min, max)
                } else {
                    (0.0, 100.0)
                };
                LivelyControlKind::Slider { min, max, step }
            }
            "checkbox" => LivelyControlKind::Checkbox,
            "dropdown" => {
                let items = obj
                    .get("items")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                LivelyControlKind::Dropdown { items }
            }
            "color" => LivelyControlKind::Color,
            "textbox" => LivelyControlKind::Textbox,
            "button" => LivelyControlKind::Button,
            _ => continue,
        };

        let label = if kind == LivelyControlKind::Label {
            val.as_str()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or(text)
                .unwrap_or_else(|| key.clone())
        } else {
            text.unwrap_or_else(|| key.clone())
        };

        let default_value = match &kind {
            LivelyControlKind::Slider { min, max, .. } => {
                let n = val.as_f64().unwrap_or(*min).clamp(*min, *max);
                serde_json::json!(n)
            }
            LivelyControlKind::Checkbox => serde_json::json!(val.as_bool().unwrap_or(false)),
            LivelyControlKind::Dropdown { items } => {
                let max_idx = items.len().saturating_sub(1) as u64;
                let idx = val.as_u64().unwrap_or(0).min(max_idx);
                serde_json::json!(idx)
            }
            LivelyControlKind::Color => {
                let rgb = val
                    .as_str()
                    .and_then(parse_hex_rgb)
                    .unwrap_or([255, 255, 255]);
                serde_json::json!(format_hex_rgb(rgb))
            }
            LivelyControlKind::Textbox => {
                serde_json::json!(val.as_str().unwrap_or(""))
            }
            LivelyControlKind::Label | LivelyControlKind::Button => serde_json::Value::Null,
        };

        out.push(LivelyPropertySchema {
            key,
            label,
            help,
            kind,
            default_value,
        });
    }
    out
}

/// Read default property values from sibling `LivelyProperties.json` if present.
pub fn read_lively_property_defaults(entry_path: &Path) -> Vec<(String, serde_json::Value)> {
    read_lively_property_schema(entry_path)
        .into_iter()
        .filter(|s| !matches!(s.kind, LivelyControlKind::Label | LivelyControlKind::Button))
        .map(|s| (s.key, s.default_value))
        .collect()
}

/// Merge Lively defaults with persisted user overrides (user overrides take precedence).
pub fn merged_lively_properties(
    entry_path: &Path,
    overrides: Option<&WebPropertyMap>,
) -> Vec<(String, serde_json::Value)> {
    let mut out = read_lively_property_defaults(entry_path);
    if let Some(map) = overrides {
        for (name, val) in map {
            if !is_valid_web_property_value(val) {
                continue;
            }
            if let Some(existing) = out.iter_mut().find(|(k, _)| k == name) {
                existing.1 = val.clone();
            } else {
                out.push((name.clone(), val.clone()));
            }
        }
    }
    out
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Wallpaper {
    pub id: String,
    pub title: String,
    pub kind: Kind,
    pub path: Option<PathBuf>,
    pub favorite: bool,
    pub width: u32,
    pub height: u32,
    pub fps: Option<f32>,
    pub thumbnail: Option<PathBuf>,
    #[serde(
        default,
        deserialize_with = "deserialize_proxy_paths",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub proxy_path: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
}

impl Wallpaper {
    pub fn resolution(&self) -> String {
        format!("{} × {}", self.width, self.height)
    }

    pub fn frame_rate(&self) -> String {
        self.fps
            .map_or_else(|| "Auto".into(), |fps| format!("{fps:.0} FPS"))
    }
}

/// Strictly opt-in automatic wallpaper rotation settings (disabled by default).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RotationSettings {
    pub enabled: bool,
    pub interval_secs: u64,
    pub shuffle: bool,
    pub favorites_only: bool,
}

impl Default for RotationSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: DEFAULT_ROTATION_SECS,
            shuffle: false,
            favorites_only: false,
        }
    }
}

impl RotationSettings {
    pub fn clamp(&mut self) -> bool {
        let clamped = self
            .interval_secs
            .clamp(MIN_ROTATION_SECS, MAX_ROTATION_SECS);
        if clamped != self.interval_secs {
            self.interval_secs = clamped;
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub library: Vec<Wallpaper>,
    pub current: String,
    pub assignments: BTreeMap<String, String>,
    pub paused: bool,
    pub muted: bool,
    pub volume: u8,
    #[serde(default = "default_brightness")]
    pub brightness: f32,
    pub fps: Fps,
    pub scaling: Scaling,
    pub audio_reactive: bool,
    pub audio_gain: f32,
    pub shader_speed: f32,
    pub shader_color: [u8; 3],
    #[serde(default)]
    pub shader_scale: ShaderScale,
    pub hotkey: bool,
    /// Hold the wallpaper while a fullscreen app is in the foreground.
    pub pause_fullscreen: bool,
    /// Hold the wallpaper while the device runs on battery.
    pub pause_battery: bool,
    /// Whether bundled example shaders have been seeded on initial setup.
    #[serde(default)]
    pub seeded_examples: bool,
    /// Built-in default wallpaper slugs that have already been seeded once (never resurrected).
    #[serde(default)]
    pub seeded_defaults: Vec<String>,
    /// Automatically check, download, and install verified GitHub updates on Studio launch.
    #[serde(default)]
    pub auto_update: bool,
    /// Opt-in anonymous crash reporting and daily hardware summary (default off).
    #[serde(default)]
    pub diagnostics_enabled: bool,
    /// Whether the one-time Studio diagnostics consent prompt has been answered.
    #[serde(default = "default_true")]
    pub diagnostics_prompt_shown: bool,
    /// Independent procedural cursor effects settings.
    #[serde(default)]
    pub cursor: CursorSettings,
    /// Per-wallpaper `LivelyProperties.json` user overrides keyed by wallpaper ID.
    #[serde(default)]
    pub web_properties: BTreeMap<String, WebPropertyMap>,
    /// Optional automatic wallpaper rotation (disabled by default).
    #[serde(default)]
    pub rotation: RotationSettings,
    /// Launch Nivox Wallpaper automatically when Windows starts (default on).
    #[serde(default = "default_true")]
    pub start_with_windows: bool,
}

fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            library: Vec::new(),
            current: String::new(),
            assignments: BTreeMap::new(),
            paused: false,
            muted: false,
            volume: 80,
            brightness: DEFAULT_BRIGHTNESS,
            fps: Fps::Auto,
            scaling: Scaling::Fill,
            audio_reactive: false,
            audio_gain: 1.0,
            shader_speed: 1.0,
            shader_color: [255; 3],
            shader_scale: ShaderScale::Low,
            hotkey: true,
            pause_fullscreen: true,
            pause_battery: false,
            seeded_examples: false,
            seeded_defaults: Vec::new(),
            auto_update: false,
            diagnostics_enabled: false,
            diagnostics_prompt_shown: true,
            cursor: CursorSettings::default(),
            web_properties: BTreeMap::new(),
            rotation: RotationSettings::default(),
            start_with_windows: true,
        }
    }
}

impl Config {
    pub fn wallpaper(&self, id: &str) -> Option<&Wallpaper> {
        self.library.iter().find(|item| item.id == id)
    }

    pub fn assigned(&self, monitor: &str) -> &str {
        if self.scaling != Scaling::Span {
            return self
                .assignments
                .get(monitor)
                .map_or(&self.current, String::as_str);
        }
        &self.current
    }

    pub fn has_selection(&self, displays: &[Display]) -> bool {
        displays.iter().any(|d| !self.assigned(&d.id).is_empty())
    }

    pub fn next(&self) -> Option<String> {
        if self.library.is_empty() {
            return None;
        }
        let index = self.library.iter().position(|item| item.id == self.current);
        Some(
            self.library[index.map_or(0, |i| (i + 1) % self.library.len())]
                .id
                .clone(),
        )
    }

    /// Select the next wallpaper ID according to `rotation` rules (`shuffle`, `favorites_only`).
    /// Returns `None` if fewer than 2 eligible wallpapers exist.
    pub fn next_rotation_id(&self, rng_seed: u64) -> Option<String> {
        let pool: Vec<&Wallpaper> = self
            .library
            .iter()
            .filter(|w| !self.rotation.favorites_only || w.favorite)
            .collect();
        if pool.len() < 2 {
            return None;
        }
        let current_id = if !self.current.is_empty() {
            self.current.as_str()
        } else {
            self.assignments.values().next().map_or("", String::as_str)
        };
        if self.rotation.shuffle {
            let candidates: Vec<&Wallpaper> = pool
                .iter()
                .copied()
                .filter(|w| w.id != current_id)
                .collect();
            if candidates.is_empty() {
                return None;
            }
            let idx = (rng_seed % candidates.len() as u64) as usize;
            Some(candidates[idx].id.clone())
        } else {
            let index = pool.iter().position(|w| w.id == current_id);
            Some(pool[index.map_or(0, |i| (i + 1) % pool.len())].id.clone())
        }
    }

    pub fn load() -> Result<Self> {
        let (config, _) = Self::load_with_clean_flag()?;
        Ok(config)
    }

    pub fn load_with_clean_flag() -> Result<(Self, bool)> {
        let path = config_path()?;
        Self::load_from_path_with_status(&path, startup_enabled, true)
    }

    #[cfg(test)]
    fn load_from_path(
        path: &Path,
        os_startup_enabled: impl FnOnce() -> bool,
        persist_on_change: bool,
    ) -> Result<Self> {
        let (config, _) =
            Self::load_from_path_with_status(path, os_startup_enabled, persist_on_change)?;
        Ok(config)
    }

    fn load_from_path_with_status(
        path: &Path,
        os_startup_enabled: impl FnOnce() -> bool,
        persist_on_change: bool,
    ) -> Result<(Self, bool)> {
        let mut needs_startup_migration_save = false;
        let mut loaded_cleanly = true;
        let mut config = match File::open(path) {
            Ok(file) => {
                let over_limit = file
                    .metadata()
                    .is_ok_and(|meta| meta.len() > 16 * 1024 * 1024);
                if over_limit {
                    let _ = fs::copy(path, path.with_extension("json.corrupt"));
                    loaded_cleanly = false;
                    Self::default()
                } else {
                    match serde_json::from_reader::<_, serde_json::Value>(file) {
                        Ok(value) => {
                            let has_startup_key = value
                                .as_object()
                                .is_some_and(|obj| obj.contains_key("start_with_windows"));
                            match serde_json::from_value::<Self>(value) {
                                Ok(mut cfg) => {
                                    if !has_startup_key {
                                        // Preserve existing v0.1.6 user startup state when key is absent.
                                        cfg.start_with_windows = os_startup_enabled();
                                        needs_startup_migration_save = true;
                                    }
                                    cfg
                                }
                                Err(_) => {
                                    let _ = fs::copy(path, path.with_extension("json.corrupt"));
                                    loaded_cleanly = false;
                                    Self::default()
                                }
                            }
                        }
                        Err(_) => {
                            // A damaged settings file must never keep the daemon from
                            // starting; back it up and continue with defaults.
                            let _ = fs::copy(path, path.with_extension("json.corrupt"));
                            loaded_cleanly = false;
                            Self::default()
                        }
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                loaded_cleanly = false;
                Self::default()
            }
            Err(error) => return Err(error).with_context(|| format!("Open {}", path.display())),
        };
        let before_sanitize_len = config.library.len();
        let sanitized = config.sanitize();
        if config.library.len() != before_sanitize_len {
            loaded_cleanly = false;
        }
        let changed =
            config.remove_starter_wallpapers() || sanitized || needs_startup_migration_save;
        if changed && persist_on_change {
            config.save()?;
        }
        Ok((config, loaded_cleanly))
    }

    /// Normalize and validate persisted settings to guard against tampered or
    /// non-finite values without discarding offline external-drive items.
    fn sanitize(&mut self) -> bool {
        let mut changed = false;
        let clamped_volume = self.volume.min(100);
        if clamped_volume != self.volume {
            self.volume = clamped_volume;
            changed = true;
        }
        let clean_brightness = sanitize_brightness(self.brightness);
        if (clean_brightness - self.brightness).abs() > f32::EPSILON || !self.brightness.is_finite()
        {
            self.brightness = clean_brightness;
            changed = true;
        }
        let clean_gain = if self.audio_gain.is_finite() {
            self.audio_gain.clamp(0.0, 3.0)
        } else {
            1.0
        };
        if (clean_gain - self.audio_gain).abs() > f32::EPSILON || !self.audio_gain.is_finite() {
            self.audio_gain = clean_gain;
            changed = true;
        }
        let clean_speed = if self.shader_speed.is_finite() {
            self.shader_speed.clamp(0.1, 3.0)
        } else {
            1.0
        };
        if (clean_speed - self.shader_speed).abs() > f32::EPSILON || !self.shader_speed.is_finite()
        {
            self.shader_speed = clean_speed;
            changed = true;
        }
        let before_lib = self.library.len();
        self.library.retain_mut(|item| {
            if !validate_safe_id(&item.id) {
                return false;
            }
            let trimmed: String = item.title.trim().chars().take(100).collect();
            if trimmed.is_empty() {
                return false;
            }
            if trimmed != item.title {
                item.title = trimmed;
                changed = true;
            }
            let valid_fps = item
                .fps
                .filter(|fps| fps.is_finite() && *fps > 0.0 && *fps <= 240.0);
            if valid_fps != item.fps {
                item.fps = valid_fps;
                changed = true;
            }
            if item.kind == Kind::Builtin {
                if item.path.is_some() {
                    item.path = None;
                    changed = true;
                }
            } else {
                let Some(path) = item.path.as_deref() else {
                    return false;
                };
                if !is_safe_syntactic_local_path(path)
                    || Kind::from_path(path).ok() != Some(item.kind)
                {
                    return false;
                }
            }
            if let Some(thumb) = item.thumbnail.as_deref()
                && validate_thumbnail_path(thumb).is_none()
            {
                item.thumbnail = None;
                changed = true;
            }
            let before_proxies = item.proxy_path.len();
            item.proxy_path
                .retain(|proxy| is_safe_syntactic_local_path(proxy));
            if item.proxy_path.len() != before_proxies {
                changed = true;
            }
            if let Some(hash) = item.content_hash.as_deref()
                && (hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                item.content_hash = None;
                changed = true;
            }
            true
        });
        if self.library.len() != before_lib {
            changed = true;
        }
        let before_assign = self.assignments.len();
        self.assignments.retain(|display, id| {
            !display.is_empty()
                && display.len() <= 128
                && !display.contains('\0')
                && validate_safe_id(id)
                && self.library.iter().any(|item| item.id == *id)
        });
        if self.assignments.len() != before_assign {
            changed = true;
        }
        if !self.current.is_empty()
            && (!validate_safe_id(&self.current)
                || !self.library.iter().any(|item| item.id == self.current))
        {
            self.current.clear();
            changed = true;
        }
        let before_web = self.web_properties.len();
        self.web_properties.retain(|id, props| {
            if !validate_safe_id(id) || !self.library.iter().any(|item| item.id == *id) {
                return false;
            }
            let before_props = props.len();
            props.retain(|k, v| {
                !k.is_empty()
                    && k.chars().count() <= 128
                    && !k.contains('\0')
                    && is_valid_web_property_value(v)
            });
            if props.len() != before_props {
                changed = true;
            }
            !props.is_empty()
        });
        if self.web_properties.len() != before_web {
            changed = true;
        }
        if self.rotation.clamp() {
            changed = true;
        }
        let before_defaults = self.seeded_defaults.len();
        self.seeded_defaults.retain(|slug| validate_safe_id(slug));
        if self.seeded_defaults.len() != before_defaults {
            changed = true;
        }
        changed
    }

    fn remove_starter_wallpapers(&mut self) -> bool {
        let old_len = self.library.len();
        let old_current = self.current.clone();
        let old_assignments = self.assignments.len();
        self.library.retain(|item| {
            let is_removed_builtin =
                item.path.is_none() && REMOVED_STARTER_WALLPAPERS.contains(&item.id.as_str());
            let is_removed_example_shader = item.path.as_deref().is_some_and(|p| {
                let norm = p.to_string_lossy().to_ascii_lowercase().replace('\\', "/");
                norm.contains("shaders/examples/")
                    && ["anime_multiverse", "nebula_drift", "synthwave_grid"]
                        .iter()
                        .any(|s| norm.contains(s))
            });
            !(is_removed_builtin || is_removed_example_shader)
        });
        self.assignments
            .retain(|_, id| self.library.iter().any(|item| item.id == *id));
        if !self.current.is_empty() && !self.library.iter().any(|item| item.id == self.current) {
            self.current.clear();
        }
        old_len != self.library.len()
            || old_current != self.current
            || old_assignments != self.assignments.len()
    }

    pub fn save(&self) -> Result<()> {
        let directory = config_dir()?;
        fs::create_dir_all(&directory)?;
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist(directory.join("config.json"))?;
        Ok(())
    }
}

pub fn config_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("NIVOX_CONFIG_DIR") {
        anyhow::ensure!(
            !path.is_empty() && !has_control_or_nul(&path),
            "Invalid NIVOX_CONFIG_DIR"
        );
        return Ok(path.into());
    }
    Ok(PathBuf::from(std::env::var_os("APPDATA").context("APPDATA is unavailable")?).join("Nivox"))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.json"))
}

pub fn logs_dir() -> Result<PathBuf> {
    Ok(config_dir()?.join("logs"))
}

/// Append a bounded diagnostic log line (`<= 1 MiB` before `.old` rotation).
pub fn append_log(file_name: &str, level: &str, message: &str) {
    if file_name.is_empty() || file_name.contains(['\\', '/', ':', '\0']) {
        return;
    }
    let Ok(dir) = logs_dir() else {
        return;
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(file_name);
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > 1_000_000) {
        let _ = fs::rename(&path, dir.join(format!("{file_name}.old")));
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let clean: String = message
        .chars()
        .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
        .take(2000)
        .collect();
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "[{secs}] [{level}] {clean}");
    }
}

/// Redact Windows account names and `%USERPROFILE%` paths before sharing logs.
pub fn redact_user_paths(text: &str) -> String {
    let mut out = text.to_owned();
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.is_empty()
    {
        out = replace_ascii_case_insensitive(&out, &profile, "%USERPROFILE%");
    }
    if let Ok(username) = std::env::var("USERNAME")
        && username.len() >= 2
    {
        out = replace_ascii_case_insensitive(&out, &username, "<user>");
    }
    out
}

pub(crate) fn replace_ascii_case_insensitive(
    haystack: &str,
    needle: &str,
    replacement: &str,
) -> String {
    if needle.is_empty() || !needle.is_ascii() {
        return haystack.replace(needle, replacement);
    }
    let hay_bytes = haystack.as_bytes();
    let needle_bytes = needle.as_bytes();
    if hay_bytes.len() < needle_bytes.len() {
        return haystack.to_owned();
    }
    let mut result = String::with_capacity(haystack.len());
    let mut i = 0;
    while i <= hay_bytes.len() - needle_bytes.len() {
        if haystack.is_char_boundary(i)
            && haystack.is_char_boundary(i + needle_bytes.len())
            && hay_bytes[i..i + needle_bytes.len()].eq_ignore_ascii_case(needle_bytes)
        {
            result.push_str(replacement);
            i += needle_bytes.len();
        } else {
            let ch = haystack[i..].chars().next().unwrap();
            result.push(ch);
            i += ch.len_utf8();
        }
    }
    result.push_str(&haystack[i..]);
    result
}

fn read_windows_reg_string(subkey: &[u16], value_name: &[u16]) -> Option<String> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::PCWSTR;

    let mut size = 0u32;
    // SAFETY: Querying registry buffer size with null output pointer.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if status.is_err() || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: Buffer is sized to `size` bytes returned by RegGetValueW.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let val = String::from_utf16_lossy(&buf[..len]).trim().to_owned();
    (!val.is_empty()).then_some(val)
}

fn read_windows_reg_dword(subkey: &[u16], value_name: &[u16]) -> Option<u32> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::PCWSTR;

    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: `value` is a valid 4-byte stack buffer matching RRF_RT_REG_DWORD.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    status.is_ok().then_some(value)
}

fn windows_version_summary() -> String {
    let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\0"
        .encode_utf16()
        .collect();
    let product_name =
        read_windows_reg_string(&subkey, &"ProductName\0".encode_utf16().collect::<Vec<_>>())
            .unwrap_or_else(|| "Windows".to_owned());
    let display_ver = read_windows_reg_string(
        &subkey,
        &"DisplayVersion\0".encode_utf16().collect::<Vec<_>>(),
    );
    let build = read_windows_reg_string(
        &subkey,
        &"CurrentBuildNumber\0".encode_utf16().collect::<Vec<_>>(),
    )
    .or_else(|| {
        read_windows_reg_string(
            &subkey,
            &"CurrentBuild\0".encode_utf16().collect::<Vec<_>>(),
        )
    });
    let ubr = read_windows_reg_dword(&subkey, &"UBR\0".encode_utf16().collect::<Vec<_>>());
    let build_str = match (build, ubr) {
        (Some(b), Some(u)) => format!("build {b}.{u}"),
        (Some(b), None) => format!("build {b}"),
        _ => "unknown build".to_owned(),
    };
    match display_ver {
        Some(ver) => format!(
            "{product_name} {ver} ({build_str}, {})",
            std::env::consts::ARCH
        ),
        None => format!("{product_name} ({build_str}, {})", std::env::consts::ARCH),
    }
}

fn tail_log_lines(path: &Path, limit: usize) -> Vec<String> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(redact_user_paths)
        .collect();
    if lines.len() > limit {
        lines.drain(0..lines.len() - limit);
    }
    lines
}

fn latest_setup_log() -> Option<(String, Vec<String>)> {
    let temp_dir = std::env::temp_dir();
    let entries = fs::read_dir(&temp_dir).ok()?;
    let newest = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("Setup Log ") && name.ends_with(".txt")
        })
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, entry.path()))
        })
        .max_by_key(|(modified, _)| *modified)?;
    let name = newest.1.file_name()?.to_string_lossy().into_owned();
    let lines = tail_log_lines(&newest.1, 15);
    (!lines.is_empty()).then_some((name, lines))
}

/// Build a privacy-safe diagnostic report (redacting usernames/paths and omitting library files)
/// ready to paste into Discord or GitHub Issues.
pub fn build_support_report(version: &str, snapshot: Option<&Snapshot>) -> String {
    let mut out = String::new();
    out.push_str("Nivox Wallpaper Diagnostic Report\n");
    out.push_str("===========================\n");
    out.push_str(&format!(
        "App Version : v{version} (installed: {})\n",
        updater::is_installed_copy()
    ));
    out.push_str(&format!("OS          : {}\n", windows_version_summary()));

    if let Some(snap) = snapshot {
        let err = snap
            .telemetry
            .error
            .as_deref()
            .map(redact_user_paths)
            .unwrap_or_else(|| "none".to_owned());
        out.push_str(&format!(
            "Daemon      : {} (error: {err})\n",
            snap.telemetry.status
        ));
        out.push_str(&format!(
            "Settings    : fps={:?}, scaling={:?}, paused={}, audio_reactive={}, auto_update={}, startup={}, library_items={}\n",
            snap.config.fps,
            snap.config.scaling,
            snap.config.paused,
            snap.config.audio_reactive,
            snap.config.auto_update,
            snap.startup,
            snap.config.library.len()
        ));
        if snap.displays.is_empty() {
            out.push_str("Displays    : none reported\n");
        } else {
            let summary: Vec<String> = snap
                .displays
                .iter()
                .map(|d| {
                    format!(
                        "{}x{} @ {} DPI{}",
                        d.width,
                        d.height,
                        d.dpi,
                        if d.primary { " (primary)" } else { "" }
                    )
                })
                .collect();
            out.push_str(&format!("Displays    : {}\n", summary.join(", ")));
        }
    } else {
        out.push_str("Daemon      : not connected\n");
    }

    if let Ok(dir) = logs_dir() {
        for file_name in ["studio.log", "daemon.log"] {
            let lines = tail_log_lines(&dir.join(file_name), 25);
            out.push_str(&format!(
                "\n--- {file_name} (last {} lines) ---\n",
                lines.len()
            ));
            if lines.is_empty() {
                out.push_str("(empty)\n");
            } else {
                for line in lines {
                    out.push_str(&line);
                    out.push('\n');
                }
            }
        }
    }

    if let Some((name, lines)) = latest_setup_log() {
        out.push_str(&format!("\n--- {name} (last {} lines) ---\n", lines.len()));
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
    }

    redact_user_paths(&out)
}

fn normalize_alnum_lower(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Returns true if `library` already contains an entry matching `default_slug`
/// (e.g. `"sleepy-cat"` matches title `"Sleepy Cat"` or folder `sleepy-cat`).
pub fn config_has_default_match(library: &[Wallpaper], default_slug: &str) -> bool {
    let target = normalize_alnum_lower(default_slug);
    if target.is_empty() {
        return false;
    }
    library.iter().any(|item| {
        if normalize_alnum_lower(&item.id) == target || normalize_alnum_lower(&item.title) == target {
            return true;
        }
        item.path.as_deref().is_some_and(|p| {
            p.components().any(|c| {
                matches!(c, Component::Normal(s) if normalize_alnum_lower(&s.to_string_lossy()) == target)
            })
        })
    })
}

/// Strip Windows verbatim (`\\?\`) and verbatim UNC prefixes for clean paths.
pub fn regular_path(path: &Path) -> PathBuf {
    let units: Vec<_> = path.as_os_str().encode_wide().collect();
    const UNC: &[u16] = &[92, 92, 63, 92, 85, 78, 67, 92];
    const VERBATIM: &[u16] = &[92, 92, 63, 92];
    if let Some(rest) = units.strip_prefix(UNC) {
        let name: Vec<_> = [92, 92].into_iter().chain(rest.iter().copied()).collect();
        PathBuf::from(std::ffi::OsString::from_wide(&name))
    } else if let Some(rest) = units.strip_prefix(VERBATIM)
        && rest.get(1) == Some(&(b':' as u16))
    {
        PathBuf::from(std::ffi::OsString::from_wide(rest))
    } else {
        path.to_owned()
    }
}

pub fn validate_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn has_control_or_nul(value: &std::ffi::OsStr) -> bool {
    value.encode_wide().any(|unit| unit < 0x20 || unit == 0x7F)
}

fn has_ads_colon(path: &Path) -> bool {
    let units: Vec<_> = path.as_os_str().encode_wide().collect();
    let skip = if units.len() >= 2
        && units[0] < 128
        && (units[0] as u8).is_ascii_alphabetic()
        && units[1] == u16::from(b':')
    {
        2
    } else {
        0
    };
    units[skip..].contains(&u16::from(b':'))
}

fn is_drive_rooted(path: &Path) -> bool {
    let units: Vec<_> = path.as_os_str().encode_wide().collect();
    units.len() >= 3
        && units[0] < 128
        && (units[0] as u8).is_ascii_alphabetic()
        && units[1] == u16::from(b':')
        && (units[2] == u16::from(b'\\') || units[2] == u16::from(b'/'))
}

fn is_safe_syntactic_local_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() || has_control_or_nul(path.as_os_str()) {
        return false;
    }
    let clean = regular_path(path);
    if !is_drive_rooted(&clean) || has_ads_colon(&clean) {
        return false;
    }
    !clean
        .components()
        .any(|component| matches!(component, Component::ParentDir))
}

/// Canonicalize and validate that `path` points to a non-empty local regular
/// file (no UNC shares, Windows device namespaces, or Alternate Data Streams).
pub fn validate_local_file(path: &Path, max_bytes: Option<u64>) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        bail!("File path is empty");
    }
    if has_control_or_nul(path.as_os_str()) {
        bail!("File path contains invalid control characters");
    }
    let units: Vec<_> = path.as_os_str().encode_wide().collect();
    const DEVICE: &[u16] = &[92, 92, 46, 92];
    const VERBATIM_UNC: &[u16] = &[92, 92, 63, 92, 85, 78, 67, 92];
    const DOUBLE_SLASH: &[u16] = &[92, 92];
    if units.starts_with(DEVICE)
        || units.starts_with(VERBATIM_UNC)
        || units.starts_with(DOUBLE_SLASH) && !units.starts_with(&[92, 92, 63, 92])
    {
        bail!("Network and device paths are not supported");
    }
    let stripped_input = regular_path(path);
    if has_ads_colon(&stripped_input) {
        bail!("Alternate data streams are not allowed");
    }
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("The file is unavailable: {}", path.display()))?;
    let canon_units: Vec<_> = canonical.as_os_str().encode_wide().collect();
    if canon_units.starts_with(VERBATIM_UNC) {
        bail!(
            "Network or cloud-mounted (UNC) paths are not supported. Copy the file to a local drive first."
        );
    }
    let clean = regular_path(&canonical);
    if !is_drive_rooted(&clean) || has_ads_colon(&clean) {
        bail!("Only local drive file paths are supported");
    }
    let meta = fs::metadata(&canonical)
        .with_context(|| format!("Cannot read file metadata: {}", clean.display()))?;
    if !meta.is_file() {
        bail!("The selected path is not a regular file");
    }
    if meta.len() == 0 {
        bail!("The file is empty");
    }
    if let Some(limit) = max_bytes
        && meta.len() > limit
    {
        bail!("File exceeds the maximum allowed size of {limit} bytes");
    }
    let clean_len = clean.as_os_str().encode_wide().count();
    if clean_len >= 259 {
        Ok(canonical)
    } else {
        Ok(clean)
    }
}

/// Validate that a thumbnail path stays strictly inside `<config_dir>/thumbnails`.
pub fn validate_thumbnail_path(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() || has_control_or_nul(path.as_os_str()) {
        return None;
    }
    let thumb_dir = config_dir().ok()?.join("thumbnails");
    let file_name = path.file_name()?;
    let ext = path.extension().and_then(|e| e.to_str())?;
    if !ext.eq_ignore_ascii_case("png") {
        return None;
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let candidate = thumb_dir.join(file_name);
    let norm_path = regular_path(path).to_string_lossy().into_owned();
    let norm_candidate = regular_path(&candidate).to_string_lossy().into_owned();
    if !norm_path.eq_ignore_ascii_case(&norm_candidate) {
        return None;
    }
    if candidate.exists() {
        let canon_dir = fs::canonicalize(&thumb_dir).ok()?;
        let canon_file = fs::canonicalize(&candidate).ok()?;
        if canon_file.parent()? != canon_dir.as_path() || !fs::metadata(&canon_file).ok()?.is_file()
        {
            return None;
        }
    }
    Some(candidate)
}

/// Resolve a trusted Windows executable inside `%SystemRoot%\System32` or `%SystemRoot%`.
pub fn system_executable(name: &str) -> Result<PathBuf> {
    if name.is_empty() || name.contains(['\\', '/', ':', '\0']) || name == "." || name == ".." {
        bail!("Invalid system executable name");
    }
    let root = std::env::var_os("SystemRoot").context("SystemRoot is unavailable")?;
    let root_path = PathBuf::from(&root);
    if !root_path.is_dir() {
        bail!("SystemRoot directory is invalid");
    }
    for candidate in [root_path.join("System32").join(name), root_path.join(name)] {
        if let Ok(validated) = validate_local_file(&candidate, None) {
            return Ok(validated);
        }
    }
    bail!("Windows system executable {name} is unavailable")
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Telemetry {
    pub cpu: Option<f64>,
    pub gpu: Option<f64>,
    pub vram_mb: Option<f64>,
    pub ram_mb: Option<f64>,
    pub audio: [f32; 4],
    pub status: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Snapshot {
    pub config: Config,
    pub displays: Vec<Display>,
    pub telemetry: Telemetry,
    pub startup: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub enum Command {
    Status,
    Apply {
        id: String,
        display: String,
    },
    Import(Vec<PathBuf>),
    Rename {
        id: String,
        title: String,
    },
    Favorite(String),
    Remove(String),
    Pause(bool),
    Next,
    RotateNow,
    SetRotation(RotationSettings),
    SetVolume(u8),
    SetBrightness(f32),
    SetMuted(bool),
    SetFps(Fps),
    SetScaling(Scaling),
    SetAudio(bool),
    SetAudioGain(f32),
    SetShaderSpeed(f32),
    SetShaderColor([u8; 3]),
    SetShaderScale(ShaderScale),
    SetStartup(bool),
    SetHotkey(bool),
    SetFullscreenPause(bool),
    SetBatteryPause(bool),
    SetAutoUpdate(bool),
    SetDiagnostics(bool),
    DismissDiagnosticsPrompt,
    SetCursorSettings(CursorSettings),
    ToggleCursorEffects,
    SetWebProperty {
        id: String,
        name: String,
        value: serde_json::Value,
    },
    ResetWebProperties {
        id: String,
    },
    ClearAssignment(String),
    Exit,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Reply {
    pub snapshot: Snapshot,
    pub message: Option<String>,
    pub error: Option<String>,
}

fn pipe_name() -> Result<String> {
    let name = std::env::var("NIVOX_PIPE_NAME").unwrap_or_else(|_| PIPE_NAME.to_string());
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
        || name.contains("..")
    {
        bail!("Invalid NIVOX_PIPE_NAME");
    }
    Ok(name)
}

pub fn listen() -> Result<interprocess::local_socket::Listener> {
    Ok(ListenerOptions::new()
        .name(pipe_name()?.to_ns_name::<GenericNamespaced>()?)
        .create_sync()?)
}

pub fn send(command: &Command) -> Result<Reply> {
    let name = pipe_name()?.to_ns_name::<GenericNamespaced>()?;
    let deadline = Instant::now() + Duration::from_millis(1500);
    let stream = loop {
        match Stream::connect(name.clone()) {
            Ok(stream) => break stream,
            Err(error)
                if (error.raw_os_error() == Some(231)
                    || error.kind() == std::io::ErrorKind::WouldBlock)
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error.into()),
        }
    };
    write_message(&stream, command)?;
    read_message(&stream)
}

pub fn read_message<T: DeserializeOwned>(stream: &Stream) -> Result<T> {
    let mut line = Vec::new();
    BufReader::new(stream.take(MAX_MESSAGE)).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        bail!("Incomplete or oversized IPC message");
    }
    Ok(serde_json::from_slice(&line)?)
}

pub fn write_message<T: Serialize>(mut stream: &Stream, message: &T) -> Result<()> {
    let mut data = serde_json::to_vec(message)?;
    if data.len() as u64 >= MAX_MESSAGE {
        bail!("IPC message exceeds the size limit");
    }
    data.push(b'\n');
    stream.write_all(&data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn safe_id_and_regular_path() {
        assert!(validate_safe_id("wall-123_abc"));
        assert!(!validate_safe_id(""));
        assert!(!validate_safe_id("../evil"));
        assert!(!validate_safe_id("a/b"));
        assert!(!validate_safe_id("a\\b"));
        assert_eq!(
            regular_path(Path::new(r"\\?\C:\Wallpapers\a.mp4")),
            PathBuf::from(r"C:\Wallpapers\a.mp4")
        );
    }

    #[test]
    fn validate_local_file_rejects_device_unc_and_ads() {
        assert!(validate_local_file(Path::new(""), None).is_err());
        assert!(validate_local_file(Path::new(r"\\.\NUL"), None).is_err());
        assert!(validate_local_file(Path::new(r"\\server\share\a.mp4"), None).is_err());
        assert!(validate_local_file(Path::new(r"C:\test.mp4:stream"), None).is_err());

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        writeln!(tmp, "hello").unwrap();
        let ok = validate_local_file(tmp.path(), Some(1024)).unwrap();
        assert!(ok.is_file());
        assert!(validate_local_file(tmp.path(), Some(1)).is_err());
    }

    #[test]
    fn config_sanitize_clamps_nan_and_drops_bad_items() {
        let mut config = Config {
            volume: 250,
            audio_gain: f32::NAN,
            shader_speed: f32::INFINITY,
            current: "../bad".into(),
            library: vec![
                Wallpaper {
                    id: "../bad".into(),
                    title: "bad".into(),
                    kind: Kind::Wgsl,
                    path: Some(PathBuf::from(r"C:\good.wgsl")),
                    favorite: false,
                    width: 1920,
                    height: 1080,
                    fps: None,
                    thumbnail: None,
                    proxy_path: Vec::new(),
                    content_hash: None,
                },
                Wallpaper {
                    id: "good-1".into(),
                    title: "  Valid  ".into(),
                    kind: Kind::Wgsl,
                    path: Some(PathBuf::from(r"C:\good.wgsl")),
                    favorite: true,
                    width: 1920,
                    height: 1080,
                    fps: Some(f32::NAN),
                    thumbnail: Some(PathBuf::from(r"C:\Windows\System32\evil.png")),
                    proxy_path: Vec::new(),
                    content_hash: None,
                },
            ],
            ..Default::default()
        };
        assert!(config.sanitize());
        assert_eq!(config.volume, 100);
        assert_eq!(config.audio_gain, 1.0);
        assert_eq!(config.shader_speed, 1.0);
        assert!(config.current.is_empty());
        assert_eq!(config.library.len(), 1);
        assert_eq!(config.library[0].title, "Valid");
        assert_eq!(config.library[0].fps, None);
        assert_eq!(config.library[0].thumbnail, None);
    }

    #[test]
    fn hlsl_validation_blocks_includes_and_nulls() {
        assert!(
            shaders::validate_hlsl_source("float4 fs_main() : SV_Target { return 0; }").is_ok()
        );
        assert!(shaders::validate_hlsl_source("  #include \"C:/secret.txt\"").is_err());
        assert!(shaders::validate_hlsl_source("float4 x;\0").is_err());
        assert!(shaders::validate_hlsl_source("   ").is_err());
    }

    #[test]
    fn config_defaults_and_config_path() {
        let cfg = Config::default();
        assert!(!cfg.seeded_examples);
        assert!(!cfg.auto_update);
        assert!(cfg.diagnostics_prompt_shown);

        let parsed: Config = serde_json::from_str("{}").unwrap();
        assert!(!parsed.seeded_examples);
        assert!(!parsed.auto_update);
        assert!(parsed.diagnostics_prompt_shown);

        let partial: Config = serde_json::from_str(r#"{"paused": true, "volume": 42}"#).unwrap();
        assert!(partial.paused);
        assert_eq!(partial.volume, 42);
        assert!(!partial.auto_update);
        assert!(partial.diagnostics_prompt_shown);

        let path = config_path().unwrap();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("config.json")
        );
    }

    #[test]
    fn find_precompiled_spirv_validates_sibling_spv() {
        let dir = tempfile::tempdir().unwrap();
        let hlsl = dir.path().join("example.hlsl");
        fs::write(&hlsl, "float4 fs_main() : SV_Target { return 0; }").unwrap();
        assert!(shaders::find_precompiled_spirv(&hlsl).is_none());

        let spv = dir.path().join("example.spv");
        // Too short (< 20 bytes)
        fs::write(&spv, 0x0723_0203u32.to_le_bytes()).unwrap();
        assert!(shaders::find_precompiled_spirv(&hlsl).is_none());

        // Wrong magic
        let mut bad_magic = vec![0u8; 20];
        bad_magic[..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        fs::write(&spv, &bad_magic).unwrap();
        assert!(shaders::find_precompiled_spirv(&hlsl).is_none());

        // Unaligned length
        let mut unaligned = vec![0u8; 21];
        unaligned[..4].copy_from_slice(&0x0723_0203u32.to_le_bytes());
        fs::write(&spv, &unaligned).unwrap();
        assert!(shaders::find_precompiled_spirv(&hlsl).is_none());

        // Valid 20-byte SPIR-V header
        let mut valid = vec![0u8; 20];
        valid[..4].copy_from_slice(&0x0723_0203u32.to_le_bytes());
        valid[4..8].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        fs::write(&spv, &valid).unwrap();
        let words = shaders::find_precompiled_spirv(&hlsl).unwrap();
        assert_eq!(words.len(), 5);
        assert_eq!(words[0], 0x0723_0203);
        assert_eq!(words[1], 0x0001_0000);
    }

    #[test]
    fn support_report_redacts_username_and_userprofile() {
        let mut snap = Snapshot::default();
        snap.config.library.push(Wallpaper {
            id: "secret-id".into(),
            title: "MyPrivateVideoTitle".into(),
            kind: Kind::Mp4,
            path: Some(PathBuf::from("C:\\SecretFolder\\PrivateMovie.mp4")),
            favorite: false,
            width: 1920,
            height: 1080,
            fps: Some(60.0),
            thumbnail: None,
            proxy_path: Vec::new(),
            content_hash: None,
        });
        snap.telemetry.status = "Wallpaper playing".into();
        let report = build_support_report("0.1.3", Some(&snap));
        assert!(report.contains("App Version : v0.1.3"));
        assert!(!report.contains("MyPrivateVideoTitle"));
        assert!(!report.contains("PrivateMovie.mp4"));
        if let Ok(user) = std::env::var("USERNAME")
            && user.len() >= 2
        {
            assert!(!report.to_lowercase().contains(&user.to_lowercase()));
        }
    }

    #[test]
    fn lively_web_resolution_and_properties() {
        assert_eq!(
            Kind::from_path(Path::new(r"C:\walls\cat\index.html")).unwrap(),
            Kind::Web
        );
        assert!(Kind::Web.web());
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("index.html");
        fs::write(&entry, "<html><body>cat</body></html>").unwrap();
        let thumb = dir.path().join("thumbnail.jpg");
        fs::write(&thumb, b"fakejpg").unwrap();
        fs::write(
            dir.path().join("LivelyInfo.json"),
            r#"{"Title":"Sleepy Cat","FileName":"index.html","Thumbnail":"thumbnail.jpg"}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("LivelyProperties.json"),
            r#"{"lbl":{"type":"label","value":"X"},"petting":{"type":"checkbox","value":true},"size":{"type":"slider","value":32}}"#,
        )
        .unwrap();

        let meta = resolve_lively_source(dir.path()).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Sleepy Cat"));
        assert_eq!(
            meta.entry.file_name().and_then(|n| n.to_str()),
            Some("index.html")
        );
        assert_eq!(
            meta.thumbnail
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("thumbnail.jpg")
        );
        let props = read_lively_property_defaults(&meta.entry);
        assert_eq!(props.len(), 2);
        assert!(
            props
                .iter()
                .any(|(k, v)| k == "petting" && v == &serde_json::Value::Bool(true))
        );

        let schema = read_lively_property_schema(&meta.entry);
        assert_eq!(schema.len(), 3);
        assert_eq!(schema[0].kind, LivelyControlKind::Label);
        assert_eq!(schema[0].label, "X");
        assert_eq!(schema[1].key, "petting");
        assert_eq!(schema[2].key, "size");
        assert_eq!(parse_hex_rgb("#8D8F9F"), Some([0x8D, 0x8F, 0x9F]));
        assert_eq!(format_hex_rgb([0x8D, 0x8F, 0x9F]), "#8D8F9F");
    }

    #[test]
    fn rotation_settings_clamping_sequential_and_shuffle() {
        let mut rot = RotationSettings {
            enabled: true,
            interval_secs: 2,
            shuffle: false,
            favorites_only: false,
        };
        assert!(rot.clamp());
        assert_eq!(rot.interval_secs, MIN_ROTATION_SECS);
        rot.interval_secs = MAX_ROTATION_SECS + 500;
        assert!(rot.clamp());
        assert_eq!(rot.interval_secs, MAX_ROTATION_SECS);

        let make_item = |id: &str, fav: bool| Wallpaper {
            id: id.into(),
            title: id.into(),
            kind: Kind::Wgsl,
            path: Some(PathBuf::from(format!("C:\\walls\\{id}.wgsl"))),
            favorite: fav,
            width: 1920,
            height: 1080,
            fps: None,
            thumbnail: None,
            proxy_path: Vec::new(),
            content_hash: None,
        };

        // Fewer than 2 items -> None (no-op)
        let mut cfg = Config {
            library: vec![make_item("a", true)],
            current: "a".into(),
            rotation: RotationSettings {
                enabled: true,
                interval_secs: 15,
                shuffle: false,
                favorites_only: false,
            },
            ..Default::default()
        };
        assert_eq!(cfg.next_rotation_id(42), None);

        // Sequential across 3 items
        cfg.library = vec![
            make_item("a", true),
            make_item("b", false),
            make_item("c", true),
        ];
        assert_eq!(cfg.next_rotation_id(0).as_deref(), Some("b"));
        cfg.current = "b".into();
        assert_eq!(cfg.next_rotation_id(0).as_deref(), Some("c"));
        cfg.current = "c".into();
        assert_eq!(cfg.next_rotation_id(0).as_deref(), Some("a"));

        // Shuffle never immediately repeats current across seeds
        cfg.rotation.shuffle = true;
        for seed in 0..20 {
            let pick = cfg.next_rotation_id(seed).unwrap();
            assert_ne!(pick, "c");
        }

        // Favorites-only restricts pool to ["a", "c"]
        cfg.rotation.favorites_only = true;
        cfg.rotation.shuffle = false;
        cfg.current = "a".into();
        assert_eq!(cfg.next_rotation_id(0).as_deref(), Some("c"));
        cfg.current = "c".into();
        assert_eq!(cfg.next_rotation_id(0).as_deref(), Some("a"));

        // Fewer than 2 favorites -> None when favorites_only=true
        cfg.library[2].favorite = false;
        assert_eq!(cfg.next_rotation_id(0), None);
    }

    #[test]
    fn legacy_v016_config_deserializes_with_external_paths_and_empty_seeded_defaults() {
        let legacy_json = r#"{
            "library": [{
                "id": "wall-ext1",
                "title": "Sleepy Cat",
                "kind": "Web",
                "path": "C:\\Users\\Alice\\Saved-Wallpapers\\sleepy-cat\\index.html",
                "favorite": false,
                "width": 1920,
                "height": 1080,
                "fps": null,
                "thumbnail": null
            }],
            "current": "wall-ext1",
            "assignments": {},
            "paused": false,
            "muted": false,
            "volume": 80
        }"#;
        let mut cfg: Config = serde_json::from_str(legacy_json).unwrap();
        cfg.sanitize();
        assert!(cfg.seeded_defaults.is_empty());
        assert!(!cfg.auto_update);
        assert_eq!(cfg.library.len(), 1);
        assert_eq!(
            cfg.library[0].path.as_deref(),
            Some(Path::new(
                r"C:\Users\Alice\Saved-Wallpapers\sleepy-cat\index.html"
            ))
        );
        assert!(config_has_default_match(&cfg.library, "sleepy-cat"));
    }

    #[test]
    fn nivox_info_and_properties_resolve_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("index.html"),
            "<html><body>cat</body></html>",
        )
        .unwrap();
        fs::write(dir.path().join("thumbnail.jpg"), b"fakejpg").unwrap();
        fs::write(
            dir.path().join("NivoxInfo.json"),
            r#"{"Title":"Sleepy Cat","FileName":"index.html","Thumbnail":"thumbnail.jpg"}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("NivoxProperties.json"),
            r#"{"size":{"type":"slider","value":32,"min":0,"max":100,"step":1,"text":"Size"}}"#,
        )
        .unwrap();

        let meta = resolve_lively_source(dir.path()).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Sleepy Cat"));
        assert!(meta.entry.ends_with("index.html"));
        assert!(
            meta.thumbnail
                .as_deref()
                .unwrap()
                .ends_with("thumbnail.jpg")
        );

        let schema = read_lively_property_schema(&meta.entry);
        assert_eq!(schema.len(), 1);
        assert_eq!(schema[0].key, "size");
        assert_eq!(schema[0].label, "Size");
    }

    #[test]
    fn start_with_windows_defaults_true_keeps_auto_update_false_and_respects_explicit_false() {
        let empty_cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(empty_cfg.start_with_windows);
        assert!(!empty_cfg.auto_update);

        let default_cfg = Config::default();
        assert!(default_cfg.start_with_windows);
        assert!(!default_cfg.auto_update);

        let mut disabled_cfg: Config =
            serde_json::from_str(r#"{"start_with_windows":false}"#).unwrap();
        assert!(!disabled_cfg.start_with_windows);
        assert!(!disabled_cfg.auto_update);
        disabled_cfg.sanitize();
        assert!(!disabled_cfg.start_with_windows);
        assert!(!disabled_cfg.auto_update);
    }

    #[test]
    fn config_load_missing_defaults_true_while_existing_omitted_key_preserves_os_state() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_file = tmp.path().join("config.json");

        // 1. Missing config.json -> default true, auto_update false.
        let fresh = Config::load_from_path(&cfg_file, || false, false).unwrap();
        assert!(fresh.start_with_windows);
        assert!(!fresh.auto_update);

        // 2. Existing v0.1.6 config.json omitting start_with_windows preserves OS off (false).
        fs::write(&cfg_file, r#"{"library":[],"volume":80}"#).unwrap();
        let migrated_off = Config::load_from_path(&cfg_file, || false, false).unwrap();
        assert!(!migrated_off.start_with_windows);
        assert!(!migrated_off.auto_update);

        // 3. Explicit false stays false even if OS startup reports true.
        fs::write(
            &cfg_file,
            r#"{"start_with_windows":false,"auto_update":false}"#,
        )
        .unwrap();
        let explicit_off = Config::load_from_path(&cfg_file, || true, false).unwrap();
        assert!(!explicit_off.start_with_windows);

        // 4. Explicit true stays true even if OS startup reports false.
        fs::write(
            &cfg_file,
            r#"{"start_with_windows":true,"auto_update":false}"#,
        )
        .unwrap();
        let explicit_on = Config::load_from_path(&cfg_file, || false, false).unwrap();
        assert!(explicit_on.start_with_windows);
    }

    #[test]
    fn brightness_defaults_to_one_and_clamps_invalid_values() {
        let missing_cfg: Config = serde_json::from_str("{}").unwrap();
        assert!((missing_cfg.brightness - 1.0).abs() < f32::EPSILON);

        let mut cfg = Config {
            brightness: f32::NAN,
            ..Default::default()
        };
        assert!(cfg.sanitize());
        assert!((cfg.brightness - 1.0).abs() < f32::EPSILON);

        cfg.brightness = -0.25;
        assert!(cfg.sanitize());
        assert!((cfg.brightness - MIN_BRIGHTNESS).abs() < f32::EPSILON);

        cfg.brightness = 9.0;
        assert!(cfg.sanitize());
        assert!((cfg.brightness - MAX_BRIGHTNESS).abs() < f32::EPSILON);

        cfg.brightness = 1.45;
        assert!(!cfg.sanitize());
        assert!((cfg.brightness - 1.45).abs() < f32::EPSILON);
    }

    #[test]
    fn proxy_path_compat_deserializes_missing_single_and_vec_plus_clean_flag() {
        let legacy: Wallpaper = serde_json::from_str(
            r#"{"id":"w1","title":"A","kind":"Mp4","path":"C:\\a.mp4","favorite":false,"width":1920,"height":1080}"#,
        )
        .unwrap();
        assert!(legacy.proxy_path.is_empty());

        let v019: Wallpaper = serde_json::from_str(
            r#"{"id":"w1","title":"A","kind":"Mp4","path":"C:\\a.mp4","favorite":false,"width":1920,"height":1080,"proxy_path":"C:\\cache\\p1.mp4"}"#,
        )
        .unwrap();
        assert_eq!(v019.proxy_path, vec![PathBuf::from(r"C:\cache\p1.mp4")]);

        let v0110: Wallpaper = serde_json::from_str(
            r#"{"id":"w1","title":"A","kind":"Mp4","path":"C:\\a.mp4","favorite":false,"width":1920,"height":1080,"proxy_path":["C:\\cache\\p1.mp4","C:\\cache\\p2.mp4"]}"#,
        )
        .unwrap();
        assert_eq!(v0110.proxy_path.len(), 2);

        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing.json");
        let (_, clean_missing) =
            Config::load_from_path_with_status(&missing, || true, false).unwrap();
        assert!(!clean_missing);

        let dropped = tmp.path().join("dropped.json");
        fs::write(
            &dropped,
            r#"{"library":[{"id":"../bad","title":"bad","kind":"Wgsl","path":"C:\\a.wgsl","favorite":false,"width":1920,"height":1080}]}"#,
        )
        .unwrap();
        let (cfg, clean_dropped) =
            Config::load_from_path_with_status(&dropped, || true, false).unwrap();
        assert!(cfg.library.is_empty());
        assert!(!clean_dropped);
    }
}
