use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const CONFIG_FILE_NAME: &str = "gpu_spoof.ini";
pub const LEGACY_CONFIG_FILE_NAME: &str = "gpu_spoof.toml";
pub const DEFAULT_PROFILE_ID: &str = "gtx960_4gb";

/// Default Russian-documented `gpu_spoof.ini` template auto-created next to
/// `dxgi.dll` on first launch when neither `gpu_spoof.ini` nor legacy
/// `gpu_spoof.toml` exists. Uses strict `key = "value"` syntax compatible with
/// both INI conventions (`;` comments) and TOML conventions (`#` comments).
pub const DEFAULT_CONFIG_INI: &str = r#"; ============================================================================
; GPU-Downgrader-RS (dxgi-gpu-spoofer) — конфигурация эмуляции видеокарты
; ============================================================================
; Поместите этот файл рядом с dxgi.dll (в папку с исполняемым файлом игры).
; Файл создается автоматически при первом запуске игры, если отсутствует.
; Поддерживаются комментарии через `;` и `#`. Кодировка: UTF-8.
; Для совместимости также поддерживается устаревший файл `gpu_spoof.toml`.
;
; Доступные встроенные профили (укажите значение в параметре `profile`):
;   - "gtx960_4gb"     — NVIDIA GeForce GTX 960 (GM206, Maxwell 2.0, DevID 0x1401)
;                        4096 MiB VRAM (бюджет 3840 MiB), шина 112.2 GB/s,
;                        SM 6.0, Feature Level 12_1, bus_throttle = 1.4x
;   - "gtx970_4gb"     — NVIDIA GeForce GTX 970 (GM204, Maxwell 2.0, DevID 0x13C2)
;                        4096 MiB VRAM: 3584 MiB быстрый пул (196.0 GB/s) +
;                        512 MiB медленный сегмент (28.0 GB/s), SM 6.0, FL 12_1
;                        (псевдоним: "gtx970_35_05", "gtx970")
;   - "gtx1050ti_4gb"  — NVIDIA GeForce GTX 1050 Ti (GP107, Pascal, DevID 0x1C82)
;                        4096 MiB VRAM (бюджет 3840 MiB), шина 112.1 GB/s,
;                        SM 6.2, Feature Level 12_1, bus_throttle = 1.4x
;   - "gtx1060_mobile" — NVIDIA GeForce GTX 1060 Mobile (GP106M, Pascal, DevID 0x1C20)
;                        6144 MiB VRAM (бюджет 5760 MiB), шина 192.0 GB/s,
;                        SM 6.2, Feature Level 12_1, bus_throttle = 1.0x
;                        (псевдоним: "gtx1060_mobile_6gb", "gtx1060m")
;   - "gt1030_2gb"     — NVIDIA GeForce GT 1030 (GP108, Pascal, DevID 0x1D01)
;                        2048 MiB VRAM (бюджет 1920 MiB), шина 48.0 GB/s,
;                        SM 6.2, Feature Level 12_1, bus_throttle = 2.5x
;
; Активный профиль по умолчанию: "gtx960_4gb".
; При ошибке разбора файла библиотека безопасно откатывается к "gtx960_4gb".
; ============================================================================

profile = "gtx960_4gb"

[emulation]
; Глобальное включение/отключение эмуляции
enabled = true
; Подмена DXGI_ADAPTER_DESC (имя GPU, VendorId, DeviceId, объем VRAM)
spoof_adapter_desc = true
; Понижение возможностей D3D12 (FP16, VRS, Mesh Shaders, Raytracing, SM, FL)
clamp_feature_support = true
; Жесткое ограничение бюджета VRAM (возвращает E_OUTOFMEMORY при переполнении)
enforce_vram_budget = true
; Ограничение пропускной способности (экспериментальный флаг)
simulate_bandwidth_limit = false

[logging]
; Запись журнала и итоговой сводки сессии при выходе из процесса
enabled = true
; Уровень логирования: "trace", "debug", "info", "warn", "error", "off"
level = "info"
; Путь к файлу журнала (относительно dxgi.dll или абсолютный)
file = "gpu_spoof.log"

; Необязательные точечные переопределения параметров выбранного профиля:
; [overrides]
; description = "NVIDIA GeForce GTX 970"
; vendor_id = 0x10DE
; device_id = 0x13C2
; sub_sys_id = 0x36831458
; revision = 0xA1
; dedicated_video_memory_mb = 4096
; budget_video_memory_mb = 3584
; slow_segment_mb = 512
; memory_bandwidth_gbps = 196.0
; slow_segment_bandwidth_gbps = 28.0
; max_feature_level = "12_1"
; max_shader_model = "6.0"
; resource_binding_tier = 2
; tiled_resources_tier = 2
; conservative_raster_tier = 1
; supports_fp16 = false
; supports_raytracing = false
; supports_mesh_shaders = false
; supports_vrs = false
; supports_sampler_feedback = false
; bus_throttle_factor = 1.4
; cuda_cores = 1024
; boost_clock_mhz = 1178
"#;

const MIB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureLevel {
    D3D11_0,
    D3D11_1,
    D3D12_0,
    D3D12_1,
    D3D12_2,
}

impl FeatureLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::D3D11_0 => "11_0",
            Self::D3D11_1 => "11_1",
            Self::D3D12_0 => "12_0",
            Self::D3D12_1 => "12_1",
            Self::D3D12_2 => "12_2",
        }
    }

    pub fn from_str_value(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "11_0" | "11.0" | "d3d11_0" => Some(Self::D3D11_0),
            "11_1" | "11.1" | "d3d11_1" => Some(Self::D3D11_1),
            "12_0" | "12.0" | "d3d12_0" => Some(Self::D3D12_0),
            "12_1" | "12.1" | "d3d12_1" => Some(Self::D3D12_1),
            "12_2" | "12.2" | "d3d12_2" => Some(Self::D3D12_2),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuArchitecture {
    Maxwell2,
    Pascal,
    Custom,
}

impl GpuArchitecture {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Maxwell2 => "Maxwell 2.0",
            Self::Pascal => "Pascal",
            Self::Custom => "Custom",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GpuProfile {
    pub id: String,
    pub description: String,
    pub architecture: GpuArchitecture,
    pub vendor_id: u32,
    pub device_id: u32,
    pub sub_sys_id: u32,
    pub revision: u32,
    /// Total dedicated VRAM reported via DXGI_ADAPTER_DESC::DedicatedVideoMemory (MiB).
    pub dedicated_video_memory_mb: u64,
    /// Local VRAM budget reported via IDXGIAdapter3::QueryVideoMemoryInfo (MiB).
    /// For GTX 970 this is 3584 MiB (fast 224-bit pool).
    pub budget_video_memory_mb: u64,
    /// Optional slow tail segment size in MiB (512 MiB for GTX 970 3.5+0.5 GB layout).
    pub slow_segment_mb: u64,
    /// Approximate memory bandwidth of the primary pool (GB/s).
    pub memory_bandwidth_gbps: f64,
    /// Approximate memory bandwidth of the slow tail segment, if `slow_segment_mb > 0` (GB/s).
    pub slow_segment_bandwidth_gbps: f64,
    pub max_feature_level: FeatureLevel,
    /// Highest Shader Model reported (e.g. "6.0" for Maxwell 2.0, "6.2" for Pascal).
    pub max_shader_model: String,
    /// D3D12 Resource Binding Tier (1, 2, or 3).
    pub resource_binding_tier: u8,
    /// D3D12 Tiled Resources Tier (0, 1, 2, or 3).
    pub tiled_resources_tier: u8,
    /// D3D12 Conservative Rasterization Tier (0, 1, 2, or 3).
    pub conservative_raster_tier: u8,
    pub supports_fp16: bool,
    pub supports_raytracing: bool,
    pub supports_mesh_shaders: bool,
    pub supports_vrs: bool,
    pub supports_sampler_feedback: bool,
    /// Relative slowdown factor applied to large resource transfers (> 4 MiB)
    /// to emulate narrower memory buses (e.g. 1.4x for GTX 960, 2.5x for GT 1030).
    pub bus_throttle_factor: f64,
    /// Nominal shader core count / boost clock for performance-throttling stages.
    pub cuda_cores: u32,
    pub boost_clock_mhz: u32,
}

impl GpuProfile {
    pub fn dedicated_video_memory_bytes(&self) -> u64 {
        self.dedicated_video_memory_mb.saturating_mul(MIB)
    }

    pub fn budget_video_memory_bytes(&self) -> u64 {
        self.budget_video_memory_mb.saturating_mul(MIB)
    }

    pub fn slow_segment_bytes(&self) -> u64 {
        self.slow_segment_mb.saturating_mul(MIB)
    }

    pub fn fast_segment_bytes(&self) -> u64 {
        self.dedicated_video_memory_mb
            .saturating_sub(self.slow_segment_mb)
            .saturating_mul(MIB)
    }

    pub fn from_preset(id: &str) -> Option<Self> {
        let normalized = id.trim().to_ascii_lowercase();
        let profile = match normalized.as_str() {
            "gtx960_4gb" | "gtx_960_4gb" | "gtx960" => Self {
                id: "gtx960_4gb".to_string(),
                description: "NVIDIA GeForce GTX 960".to_string(),
                architecture: GpuArchitecture::Maxwell2,
                vendor_id: 0x10DE,
                device_id: 0x1401,
                sub_sys_id: 0x8520_1043,
                revision: 0xA1,
                dedicated_video_memory_mb: 4096,
                budget_video_memory_mb: 3840,
                slow_segment_mb: 0,
                memory_bandwidth_gbps: 112.2,
                slow_segment_bandwidth_gbps: 0.0,
                max_feature_level: FeatureLevel::D3D12_1,
                max_shader_model: "6.0".to_string(),
                resource_binding_tier: 2,
                tiled_resources_tier: 2,
                conservative_raster_tier: 1,
                supports_fp16: false,
                supports_raytracing: false,
                supports_mesh_shaders: false,
                supports_vrs: false,
                supports_sampler_feedback: false,
                bus_throttle_factor: 1.4,
                cuda_cores: 1024,
                boost_clock_mhz: 1178,
            },
            "gtx970_35_05" | "gtx_970_35_05" | "gtx970_4gb" | "gtx970" => Self {
                id: "gtx970_35_05".to_string(),
                description: "NVIDIA GeForce GTX 970".to_string(),
                architecture: GpuArchitecture::Maxwell2,
                vendor_id: 0x10DE,
                device_id: 0x13C2,
                sub_sys_id: 0x3683_1458,
                revision: 0xA1,
                dedicated_video_memory_mb: 4096,
                budget_video_memory_mb: 3584,
                slow_segment_mb: 512,
                memory_bandwidth_gbps: 196.0,
                slow_segment_bandwidth_gbps: 28.0,
                max_feature_level: FeatureLevel::D3D12_1,
                max_shader_model: "6.0".to_string(),
                resource_binding_tier: 2,
                tiled_resources_tier: 2,
                conservative_raster_tier: 1,
                supports_fp16: false,
                supports_raytracing: false,
                supports_mesh_shaders: false,
                supports_vrs: false,
                supports_sampler_feedback: false,
                bus_throttle_factor: 1.0,
                cuda_cores: 1664,
                boost_clock_mhz: 1178,
            },
            "gtx1050ti_4gb" | "gtx_1050_ti" | "gtx1050ti" => Self {
                id: "gtx1050ti_4gb".to_string(),
                description: "NVIDIA GeForce GTX 1050 Ti".to_string(),
                architecture: GpuArchitecture::Pascal,
                vendor_id: 0x10DE,
                device_id: 0x1C82,
                sub_sys_id: 0x0000_10DE,
                revision: 0xA1,
                dedicated_video_memory_mb: 4096,
                budget_video_memory_mb: 3840,
                slow_segment_mb: 0,
                memory_bandwidth_gbps: 112.1,
                slow_segment_bandwidth_gbps: 0.0,
                max_feature_level: FeatureLevel::D3D12_1,
                max_shader_model: "6.2".to_string(),
                resource_binding_tier: 3,
                tiled_resources_tier: 3,
                conservative_raster_tier: 2,
                supports_fp16: false,
                supports_raytracing: false,
                supports_mesh_shaders: false,
                supports_vrs: false,
                supports_sampler_feedback: false,
                bus_throttle_factor: 1.4,
                cuda_cores: 768,
                boost_clock_mhz: 1392,
            },
            "gtx1060_mobile_6gb" | "gtx_1060_mobile" | "gtx1060_mobile" | "gtx1060m" => Self {
                id: "gtx1060_mobile_6gb".to_string(),
                description: "NVIDIA GeForce GTX 1060 Mobile".to_string(),
                architecture: GpuArchitecture::Pascal,
                vendor_id: 0x10DE,
                device_id: 0x1C20,
                sub_sys_id: 0x0000_10DE,
                revision: 0xA1,
                dedicated_video_memory_mb: 6144,
                budget_video_memory_mb: 5760,
                slow_segment_mb: 0,
                memory_bandwidth_gbps: 192.0,
                slow_segment_bandwidth_gbps: 0.0,
                max_feature_level: FeatureLevel::D3D12_1,
                max_shader_model: "6.2".to_string(),
                resource_binding_tier: 3,
                tiled_resources_tier: 3,
                conservative_raster_tier: 2,
                supports_fp16: false,
                supports_raytracing: false,
                supports_mesh_shaders: false,
                supports_vrs: false,
                supports_sampler_feedback: false,
                bus_throttle_factor: 1.0,
                cuda_cores: 1280,
                boost_clock_mhz: 1670,
            },
            "gt1030_2gb" | "gt_1030_2gb" | "gt1030" => Self {
                id: "gt1030_2gb".to_string(),
                description: "NVIDIA GeForce GT 1030".to_string(),
                architecture: GpuArchitecture::Pascal,
                vendor_id: 0x10DE,
                device_id: 0x1D01,
                sub_sys_id: 0x0000_10DE,
                revision: 0xA1,
                dedicated_video_memory_mb: 2048,
                budget_video_memory_mb: 1920,
                slow_segment_mb: 0,
                memory_bandwidth_gbps: 48.0,
                slow_segment_bandwidth_gbps: 0.0,
                max_feature_level: FeatureLevel::D3D12_1,
                max_shader_model: "6.2".to_string(),
                resource_binding_tier: 3,
                tiled_resources_tier: 3,
                conservative_raster_tier: 2,
                supports_fp16: false,
                supports_raytracing: false,
                supports_mesh_shaders: false,
                supports_vrs: false,
                supports_sampler_feedback: false,
                bus_throttle_factor: 2.5,
                cuda_cores: 384,
                boost_clock_mhz: 1468,
            },
            _ => return None,
        };
        Some(profile)
    }

    pub fn default_gtx960_4gb() -> Self {
        Self::from_preset(DEFAULT_PROFILE_ID).expect("default profile must exist")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggingConfig {
    pub enabled: bool,
    pub level: String,
    pub file: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            level: "info".to_string(),
            file: "gpu_spoof.log".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EmulationConfig {
    pub enabled: bool,
    pub spoof_adapter_desc: bool,
    pub clamp_feature_support: bool,
    pub enforce_vram_budget: bool,
    pub simulate_bandwidth_limit: bool,
}

impl Default for EmulationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            spoof_adapter_desc: true,
            clamp_feature_support: true,
            enforce_vram_budget: true,
            simulate_bandwidth_limit: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpoofConfig {
    pub profile: GpuProfile,
    pub emulation: EmulationConfig,
    pub logging: LoggingConfig,
}

impl Default for SpoofConfig {
    fn default() -> Self {
        Self {
            profile: GpuProfile::default_gtx960_4gb(),
            emulation: EmulationConfig::default(),
            logging: LoggingConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    File(PathBuf),
    AutoGenerated(PathBuf),
    DefaultMissingFile(PathBuf),
    DefaultNoDllDir,
    DefaultFallbackAfterError { path: PathBuf, reason: String },
}

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: SpoofConfig,
    pub source: ConfigSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Parse { line: usize, message: String },
    UnknownProfile(String),
    InvalidValue { key: String, message: String },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { line, message } => write!(f, "line {line}: {message}"),
            Self::UnknownProfile(name) => write!(f, "unknown GPU profile `{name}`"),
            Self::InvalidValue { key, message } => write!(f, "invalid value for `{key}`: {message}"),
        }
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone, PartialEq)]
enum TomlValue {
    String(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl TomlValue {
    fn as_str(&self, key: &str) -> Result<&str, ConfigError> {
        match self {
            Self::String(s) => Ok(s.as_str()),
            _ => Err(ConfigError::InvalidValue {
                key: key.to_string(),
                message: "expected string".to_string(),
            }),
        }
    }

    fn as_bool(&self, key: &str) -> Result<bool, ConfigError> {
        match self {
            Self::Bool(b) => Ok(*b),
            _ => Err(ConfigError::InvalidValue {
                key: key.to_string(),
                message: "expected boolean".to_string(),
            }),
        }
    }

    fn as_u64(&self, key: &str) -> Result<u64, ConfigError> {
        match self {
            Self::Int(n) if *n >= 0 => Ok(*n as u64),
            _ => Err(ConfigError::InvalidValue {
                key: key.to_string(),
                message: "expected non-negative integer".to_string(),
            }),
        }
    }

    fn as_u32(&self, key: &str) -> Result<u32, ConfigError> {
        let v = self.as_u64(key)?;
        u32::try_from(v).map_err(|_| ConfigError::InvalidValue {
            key: key.to_string(),
            message: format!("integer {v} exceeds u32 range"),
        })
    }

    fn as_u8(&self, key: &str) -> Result<u8, ConfigError> {
        let v = self.as_u64(key)?;
        u8::try_from(v).map_err(|_| ConfigError::InvalidValue {
            key: key.to_string(),
            message: format!("integer {v} exceeds u8 range"),
        })
    }

    fn as_f64(&self, key: &str) -> Result<f64, ConfigError> {
        match self {
            Self::Float(v) => Ok(*v),
            Self::Int(v) => Ok(*v as f64),
            _ => Err(ConfigError::InvalidValue {
                key: key.to_string(),
                message: "expected number".to_string(),
            }),
        }
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_basic = false;
    let mut in_literal = false;
    let mut escaped = false;

    for (idx, ch) in line.char_indices() {
        if in_basic {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_basic = false;
            }
        } else if in_literal {
            if ch == '\'' {
                in_literal = false;
            }
        } else {
            match ch {
                '"' => in_basic = true,
                '\'' => in_literal = true,
                '#' | ';' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn parse_basic_string(raw: &str, line: usize) -> Result<String, ConfigError> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| ConfigError::Parse {
            line,
            message: "unterminated double-quoted string".to_string(),
        })?;

    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    return Err(ConfigError::Parse {
                        line,
                        message: format!("unsupported escape sequence `\\{other}`"),
                    });
                }
                None => {
                    return Err(ConfigError::Parse {
                        line,
                        message: "trailing backslash in string".to_string(),
                    });
                }
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_toml_value(raw: &str, line: usize) -> Result<TomlValue, ConfigError> {
    let v = raw.trim();
    if v.is_empty() {
        return Err(ConfigError::Parse {
            line,
            message: "empty value".to_string(),
        });
    }

    if v.starts_with('"') {
        return parse_basic_string(v, line).map(TomlValue::String);
    }

    if v.starts_with('\'') {
        let inner = v
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .ok_or_else(|| ConfigError::Parse {
                line,
                message: "unterminated single-quoted string".to_string(),
            })?;
        if inner.contains('\'') {
            return Err(ConfigError::Parse {
                line,
                message: "single quote is not allowed inside a literal string".to_string(),
            });
        }
        return Ok(TomlValue::String(inner.to_string()));
    }

    if v == "true" {
        return Ok(TomlValue::Bool(true));
    }
    if v == "false" {
        return Ok(TomlValue::Bool(false));
    }

    let clean = v.replace('_', "");
    if let Some(hex) = clean.strip_prefix("0x").or_else(|| clean.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16)
            .map(TomlValue::Int)
            .map_err(|_| ConfigError::Parse {
                line,
                message: format!("invalid hexadecimal integer `{v}`"),
            });
    }
    if let Some(oct) = clean.strip_prefix("0o").or_else(|| clean.strip_prefix("0O")) {
        return i64::from_str_radix(oct, 8)
            .map(TomlValue::Int)
            .map_err(|_| ConfigError::Parse {
                line,
                message: format!("invalid octal integer `{v}`"),
            });
    }
    if let Some(bin) = clean.strip_prefix("0b").or_else(|| clean.strip_prefix("0B")) {
        return i64::from_str_radix(bin, 2)
            .map(TomlValue::Int)
            .map_err(|_| ConfigError::Parse {
                line,
                message: format!("invalid binary integer `{v}`"),
            });
    }

    if clean.contains('.') || clean.contains('e') || clean.contains('E') {
        let f = clean.parse::<f64>().map_err(|_| ConfigError::Parse {
            line,
            message: format!("invalid float `{v}`"),
        })?;
        if !f.is_finite() {
            return Err(ConfigError::Parse {
                line,
                message: format!("non-finite float `{v}` is not allowed"),
            });
        }
        return Ok(TomlValue::Float(f));
    }

    clean
        .parse::<i64>()
        .map(TomlValue::Int)
        .map_err(|_| ConfigError::Parse {
            line,
            message: format!("invalid value `{v}`"),
        })
}

fn is_valid_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn parse_toml_document(input: &str) -> Result<BTreeMap<String, TomlValue>, ConfigError> {
    let text = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let mut map = BTreeMap::new();
    let mut section = String::new();

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if let Some(rest) = line.strip_prefix('[') {
            let name = rest.strip_suffix(']').ok_or_else(|| ConfigError::Parse {
                line: line_no,
                message: "unterminated table header".to_string(),
            })?;
            let trimmed = name.trim();
            if trimmed.is_empty() || !trimmed.split('.').all(is_valid_key) {
                return Err(ConfigError::Parse {
                    line: line_no,
                    message: format!("invalid table header `[{trimmed}]`"),
                });
            }
            section = trimmed.to_ascii_lowercase();
            continue;
        }

        let (raw_key, raw_val) = line.split_once('=').ok_or_else(|| ConfigError::Parse {
            line: line_no,
            message: "expected `key = value`".to_string(),
        })?;
        let key = raw_key.trim().to_ascii_lowercase();
        if !key.split('.').all(is_valid_key) {
            return Err(ConfigError::Parse {
                line: line_no,
                message: format!("invalid key `{key}`"),
            });
        }

        let value = parse_toml_value(raw_val, line_no)?;
        let full_key = if section.is_empty() {
            key
        } else {
            format!("{section}.{key}")
        };

        if map.contains_key(&full_key) {
            return Err(ConfigError::Parse {
                line: line_no,
                message: format!("duplicate key `{full_key}`"),
            });
        }
        map.insert(full_key, value);
    }

    Ok(map)
}

pub fn parse_config(toml_text: &str) -> Result<SpoofConfig, ConfigError> {
    let table = parse_toml_document(toml_text)?;
    let mut cfg = SpoofConfig::default();

    // Select base profile first so [overrides] always layer on top regardless of key order.
    let profile_key = table
        .get("profile")
        .map(|v| ("profile", v))
        .or_else(|| table.get("gpu.profile").map(|v| ("gpu.profile", v)));

    if let Some((key, val)) = profile_key {
        let name = val.as_str(key)?;
        cfg.profile = GpuProfile::from_preset(name)
            .ok_or_else(|| ConfigError::UnknownProfile(name.to_string()))?;
    }

    for (key, val) in &table {
        match key.as_str() {
            "profile" | "gpu.profile" => {}
            "enabled" | "emulation.enabled" => cfg.emulation.enabled = val.as_bool(key)?,
            "emulation.spoof_adapter_desc" => {
                cfg.emulation.spoof_adapter_desc = val.as_bool(key)?;
            }
            "emulation.clamp_feature_support" => {
                cfg.emulation.clamp_feature_support = val.as_bool(key)?;
            }
            "emulation.enforce_vram_budget" => {
                cfg.emulation.enforce_vram_budget = val.as_bool(key)?;
            }
            "emulation.simulate_bandwidth_limit" => {
                cfg.emulation.simulate_bandwidth_limit = val.as_bool(key)?;
            }
            "overrides.description" => {
                cfg.profile.description = val.as_str(key)?.to_string();
                cfg.profile.architecture = GpuArchitecture::Custom;
            }
            "overrides.vendor_id" => cfg.profile.vendor_id = val.as_u32(key)?,
            "overrides.device_id" => cfg.profile.device_id = val.as_u32(key)?,
            "overrides.sub_sys_id" => cfg.profile.sub_sys_id = val.as_u32(key)?,
            "overrides.revision" => cfg.profile.revision = val.as_u32(key)?,
            "overrides.dedicated_video_memory_mb" => {
                let mb = val.as_u64(key)?;
                if mb == 0 {
                    return Err(ConfigError::InvalidValue {
                        key: key.clone(),
                        message: "must be greater than 0".to_string(),
                    });
                }
                cfg.profile.dedicated_video_memory_mb = mb;
            }
            "overrides.budget_video_memory_mb" => {
                cfg.profile.budget_video_memory_mb = val.as_u64(key)?;
            }
            "overrides.slow_segment_mb" => cfg.profile.slow_segment_mb = val.as_u64(key)?,
            "overrides.memory_bandwidth_gbps" => {
                let bw = val.as_f64(key)?;
                if bw < 0.0 {
                    return Err(ConfigError::InvalidValue {
                        key: key.clone(),
                        message: "must be non-negative".to_string(),
                    });
                }
                cfg.profile.memory_bandwidth_gbps = bw;
            }
            "overrides.slow_segment_bandwidth_gbps" => {
                let bw = val.as_f64(key)?;
                if bw < 0.0 {
                    return Err(ConfigError::InvalidValue {
                        key: key.clone(),
                        message: "must be non-negative".to_string(),
                    });
                }
                cfg.profile.slow_segment_bandwidth_gbps = bw;
            }
            "overrides.max_feature_level" => {
                let s = val.as_str(key)?;
                cfg.profile.max_feature_level = FeatureLevel::from_str_value(s).ok_or_else(|| {
                    ConfigError::InvalidValue {
                        key: key.clone(),
                        message: format!("unsupported feature level `{s}`"),
                    }
                })?;
            }
            "overrides.max_shader_model" => {
                cfg.profile.max_shader_model = val.as_str(key)?.to_string();
            }
            "overrides.resource_binding_tier" => {
                let tier = val.as_u8(key)?;
                if !(1..=3).contains(&tier) {
                    return Err(ConfigError::InvalidValue {
                        key: key.clone(),
                        message: "must be 1, 2, or 3".to_string(),
                    });
                }
                cfg.profile.resource_binding_tier = tier;
            }
            "overrides.tiled_resources_tier" => {
                let tier = val.as_u8(key)?;
                if tier > 3 {
                    return Err(ConfigError::InvalidValue {
                        key: key.clone(),
                        message: "must be between 0 and 3".to_string(),
                    });
                }
                cfg.profile.tiled_resources_tier = tier;
            }
            "overrides.conservative_raster_tier" => {
                let tier = val.as_u8(key)?;
                if tier > 3 {
                    return Err(ConfigError::InvalidValue {
                        key: key.clone(),
                        message: "must be between 0 and 3".to_string(),
                    });
                }
                cfg.profile.conservative_raster_tier = tier;
            }
            "overrides.supports_fp16" => {
                cfg.profile.supports_fp16 = val.as_bool(key)?;
            }
            "overrides.supports_raytracing" => {
                cfg.profile.supports_raytracing = val.as_bool(key)?;
            }
            "overrides.supports_mesh_shaders" => {
                cfg.profile.supports_mesh_shaders = val.as_bool(key)?;
            }
            "overrides.supports_vrs" => cfg.profile.supports_vrs = val.as_bool(key)?,
            "overrides.supports_sampler_feedback" => {
                cfg.profile.supports_sampler_feedback = val.as_bool(key)?;
            }
            "overrides.bus_throttle_factor" => {
                let factor = val.as_f64(key)?;
                if factor < 0.0 {
                    return Err(ConfigError::InvalidValue {
                        key: key.clone(),
                        message: "must be non-negative".to_string(),
                    });
                }
                cfg.profile.bus_throttle_factor = factor;
            }
            "overrides.cuda_cores" => cfg.profile.cuda_cores = val.as_u32(key)?,
            "overrides.boost_clock_mhz" => cfg.profile.boost_clock_mhz = val.as_u32(key)?,
            "logging.enabled" => cfg.logging.enabled = val.as_bool(key)?,
            "logging.level" => cfg.logging.level = val.as_str(key)?.to_ascii_lowercase(),
            "logging.file" => cfg.logging.file = val.as_str(key)?.to_string(),
            unknown => {
                return Err(ConfigError::InvalidValue {
                    key: unknown.to_string(),
                    message: "unrecognized configuration key".to_string(),
                });
            }
        }
    }

    // Enforce consistent VRAM partitioning invariants.
    if cfg.profile.slow_segment_mb > cfg.profile.dedicated_video_memory_mb {
        return Err(ConfigError::InvalidValue {
            key: "overrides.slow_segment_mb".to_string(),
            message: "exceeds dedicated_video_memory_mb".to_string(),
        });
    }
    if cfg.profile.budget_video_memory_mb == 0
        || cfg.profile.budget_video_memory_mb > cfg.profile.dedicated_video_memory_mb
    {
        cfg.profile.budget_video_memory_mb = cfg.profile.dedicated_video_memory_mb;
    }

    Ok(cfg)
}

pub fn load_from_path(path: &Path) -> LoadedConfig {
    let contents = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return LoadedConfig {
                config: SpoofConfig::default(),
                source: ConfigSource::DefaultMissingFile(path.to_path_buf()),
            };
        }
        Err(err) => {
            return LoadedConfig {
                config: SpoofConfig::default(),
                source: ConfigSource::DefaultFallbackAfterError {
                    path: path.to_path_buf(),
                    reason: format!("failed to read config file: {err}"),
                },
            };
        }
    };

    match parse_config(&contents) {
        Ok(config) => LoadedConfig {
            config,
            source: ConfigSource::File(path.to_path_buf()),
        },
        Err(err) => LoadedConfig {
            config: SpoofConfig::default(),
            source: ConfigSource::DefaultFallbackAfterError {
                path: path.to_path_buf(),
                reason: err.to_string(),
            },
        },
    }
}

#[cfg(windows)]
pub fn dll_directory() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HMODULE, MAX_PATH};
    use windows::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };

    let mut hmodule = crate::current_module();
    if hmodule.is_invalid() {
        let mut queried = HMODULE::default();
        let addr = dll_directory as *const () as *const u16;
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(addr),
                &mut queried,
            )
        };
        if ok.is_err() || queried.is_invalid() {
            return None;
        }
        hmodule = queried;
    }

    let mut buf = vec![0u16; MAX_PATH as usize];
    loop {
        let len = unsafe { GetModuleFileNameW(Some(hmodule), &mut buf) } as usize;
        if len == 0 {
            return None;
        }
        if len < buf.len() {
            let path = PathBuf::from(OsString::from_wide(&buf[..len]));
            return path.parent().map(Path::to_path_buf);
        }
        if buf.len() >= 32_768 {
            return None;
        }
        buf.resize(buf.len() * 2, 0);
    }
}

#[cfg(not(windows))]
pub fn dll_directory() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// Creates `gpu_spoof.ini` with the documented Russian default template if neither
/// `gpu_spoof.ini` nor the legacy `gpu_spoof.toml` exists in `dir`.
/// Returns `Ok(true)` if a new file was written, `Ok(false)` if a config already existed.
pub fn ensure_default_config_in_dir(dir: &Path) -> std::io::Result<bool> {
    use std::io::Write;
    let ini_path = dir.join(CONFIG_FILE_NAME);
    if ini_path.exists() || dir.join(LEGACY_CONFIG_FILE_NAME).exists() {
        return Ok(false);
    }
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&ini_path)
    {
        Ok(mut file) => {
            let crlf = DEFAULT_CONFIG_INI.replace('\n', "\r\n");
            file.write_all(crlf.as_bytes())?;
            let _ = file.flush();
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err),
    }
}

/// Safe to invoke from `DLL_PROCESS_ATTACH` (does not call `LoadLibrary` or touch
/// the logger mutex). Automatically generates `gpu_spoof.ini` next to `dxgi.dll`
/// on first launch.
pub fn ensure_default_config_file() -> Option<PathBuf> {
    let dir = dll_directory()?;
    match ensure_default_config_in_dir(&dir) {
        Ok(true) => Some(dir.join(CONFIG_FILE_NAME)),
        _ => None,
    }
}

static LOADED_CONFIG: OnceLock<LoadedConfig> = OnceLock::new();

pub fn get_loaded() -> &'static LoadedConfig {
    LOADED_CONFIG.get_or_init(|| match dll_directory() {
        Some(dir) => {
            let ini_path = dir.join(CONFIG_FILE_NAME);
            if ini_path.exists() {
                return load_from_path(&ini_path);
            }
            let legacy_path = dir.join(LEGACY_CONFIG_FILE_NAME);
            if legacy_path.exists() {
                return load_from_path(&legacy_path);
            }
            if matches!(ensure_default_config_in_dir(&dir), Ok(true)) {
                return LoadedConfig {
                    config: SpoofConfig::default(),
                    source: ConfigSource::AutoGenerated(ini_path),
                };
            }
            load_from_path(&ini_path)
        }
        None => LoadedConfig {
            config: SpoofConfig::default(),
            source: ConfigSource::DefaultNoDllDir,
        },
    })
}

pub fn get() -> &'static SpoofConfig {
    &get_loaded().config
}

/// Non-initializing peek used during `DLL_PROCESS_DETACH` so shutdown never
/// performs lazy disk reads if DXGI was never touched by the process.
pub fn peek_loaded() -> Option<&'static LoadedConfig> {
    LOADED_CONFIG.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_is_gtx960_4gb() {
        let cfg = SpoofConfig::default();
        assert_eq!(cfg.profile.id, "gtx960_4gb");
        assert_eq!(cfg.profile.vendor_id, 0x10DE);
        assert_eq!(cfg.profile.device_id, 0x1401);
        assert_eq!(cfg.profile.dedicated_video_memory_mb, 4096);
        assert_eq!(cfg.profile.dedicated_video_memory_bytes(), 4096 * MIB);
        assert_eq!(cfg.profile.resource_binding_tier, 2);
    }

    #[test]
    fn all_requested_presets_exist_with_expected_specs() {
        let gtx960 = GpuProfile::default_gtx960_4gb();
        assert!(!gtx960.supports_fp16);
        assert_eq!(gtx960.max_shader_model, "6.0");
        assert!((gtx960.bus_throttle_factor - 1.4).abs() < f64::EPSILON);

        let gtx970 = GpuProfile::from_preset("gtx970_35_05").unwrap();
        assert_eq!(gtx970.device_id, 0x13C2);
        assert_eq!(gtx970.dedicated_video_memory_mb, 4096);
        assert_eq!(gtx970.budget_video_memory_mb, 3584);
        assert_eq!(gtx970.slow_segment_mb, 512);
        assert_eq!(gtx970.fast_segment_bytes(), 3584 * MIB);
        assert_eq!(gtx970.slow_segment_bytes(), 512 * MIB);
        assert!(!gtx970.supports_fp16);
        assert_eq!(gtx970.max_shader_model, "6.0");
        assert!((gtx970.bus_throttle_factor - 1.0).abs() < f64::EPSILON);

        let gtx1050ti = GpuProfile::from_preset("gtx1050ti_4gb").unwrap();
        assert_eq!(gtx1050ti.device_id, 0x1C82);
        assert_eq!(gtx1050ti.dedicated_video_memory_mb, 4096);
        assert_eq!(gtx1050ti.resource_binding_tier, 3);
        assert!(!gtx1050ti.supports_fp16);
        assert_eq!(gtx1050ti.max_shader_model, "6.2");

        let gtx1060m = GpuProfile::from_preset("gtx1060_mobile_6gb").unwrap();
        assert_eq!(gtx1060m.device_id, 0x1C20);
        assert_eq!(gtx1060m.dedicated_video_memory_mb, 6144);
        assert!(!gtx1060m.supports_fp16);
        assert_eq!(gtx1060m.max_shader_model, "6.2");

        let gt1030 = GpuProfile::from_preset("gt1030_2gb").unwrap();
        assert_eq!(gt1030.device_id, 0x1D01);
        assert_eq!(gt1030.dedicated_video_memory_mb, 2048);
        assert!(!gt1030.supports_fp16);
        assert_eq!(gt1030.max_shader_model, "6.2");
        assert!((gt1030.bus_throttle_factor - 2.5).abs() < f64::EPSILON);
    }

    #[test]
    fn parses_bom_comments_sections_hex_and_overrides() {
        let raw = "\u{FEFF}# Sample config\r\n\
                   profile = \"gtx970_35_05\" # inline comment\r\n\
                   [emulation]\r\n\
                   enabled = true\r\n\
                   simulate_bandwidth_limit = true\r\n\
                   [overrides]\r\n\
                   description = 'Custom \"970\" Lab'\r\n\
                   device_id = 0x13C2\r\n\
                   dedicated_video_memory_mb = 4_096\r\n\
                   budget_video_memory_mb = 3_584\r\n\
                   slow_segment_mb = 512\r\n\
                   memory_bandwidth_gbps = 196.5\r\n\
                   max_feature_level = \"12_0\"\r\n\
                   supports_raytracing = false\r\n\
                   [logging]\r\n\
                   enabled = false\r\n\
                   level = \"Debug\"\r\n\
                   file = \"spoof_test.log\"\r\n";

        let cfg = parse_config(raw).expect("valid config must parse");
        assert_eq!(cfg.profile.id, "gtx970_35_05");
        assert_eq!(cfg.profile.description, "Custom \"970\" Lab");
        assert_eq!(cfg.profile.architecture, GpuArchitecture::Custom);
        assert_eq!(cfg.profile.device_id, 0x13C2);
        assert_eq!(cfg.profile.dedicated_video_memory_mb, 4096);
        assert_eq!(cfg.profile.budget_video_memory_mb, 3584);
        assert_eq!(cfg.profile.slow_segment_mb, 512);
        assert_eq!(cfg.profile.memory_bandwidth_gbps, 196.5);
        assert_eq!(cfg.profile.max_feature_level, FeatureLevel::D3D12_0);
        assert!(cfg.emulation.simulate_bandwidth_limit);
        assert!(!cfg.logging.enabled);
        assert_eq!(cfg.logging.level, "debug");
        assert_eq!(cfg.logging.file, "spoof_test.log");
    }

    #[test]
    fn overrides_apply_even_when_profile_key_comes_after() {
        let raw = "[overrides]\ndedicated_video_memory_mb = 3072\n[gpu]\nprofile = \"gt1030_2gb\"\n";
        let cfg = parse_config(raw).unwrap();
        assert_eq!(cfg.profile.id, "gt1030_2gb");
        assert_eq!(cfg.profile.dedicated_video_memory_mb, 3072);
    }

    #[test]
    fn rejects_invalid_profile_and_slow_segment_overflow() {
        assert!(matches!(
            parse_config("profile = \"rtx9999\""),
            Err(ConfigError::UnknownProfile(_))
        ));
        assert!(matches!(
            parse_config("profile = \"gt1030_2gb\"\n[overrides]\nslow_segment_mb = 4096\n"),
            Err(ConfigError::InvalidValue { .. })
        ));
        assert!(matches!(
            parse_config("[overrides]\nresource_binding_tier = 4\n"),
            Err(ConfigError::InvalidValue { .. })
        ));
        assert!(matches!(
            parse_config("bad_line_without_equals"),
            Err(ConfigError::Parse { line: 1, .. })
        ));
        assert!(matches!(
            parse_config("[overrides]\ndescription = 'bad'quote'\n"),
            Err(ConfigError::Parse { line: 2, .. })
        ));
    }

    #[test]
    fn missing_file_falls_back_safely_to_gtx960_4gb() {
        let missing = PathBuf::from("/nonexistent_dir_for_test/gpu_spoof.toml");
        let loaded = load_from_path(&missing);
        assert_eq!(loaded.config.profile.id, "gtx960_4gb");
        assert_eq!(loaded.source, ConfigSource::DefaultMissingFile(missing));
    }

    #[test]
    fn invalid_file_falls_back_safely_with_reason() {
        let path = std::env::temp_dir().join("dxgi_spoof_invalid_test.toml");
        fs::write(&path, "profile = \"unknown_gpu\"\n").unwrap();
        let loaded = load_from_path(&path);
        let _ = fs::remove_file(&path);
        assert_eq!(loaded.config.profile.id, "gtx960_4gb");
        assert!(matches!(
            loaded.source,
            ConfigSource::DefaultFallbackAfterError { .. }
        ));
    }

    #[test]
    fn default_ini_template_parses_cleanly_and_supports_semicolon_comments() {
        let cfg = parse_config(DEFAULT_CONFIG_INI).expect("DEFAULT_CONFIG_INI must parse cleanly");
        assert_eq!(cfg.profile.id, "gtx960_4gb");
        assert!(cfg.emulation.enabled);
        assert!(cfg.logging.enabled);

        let semi = "; ini comment\nprofile = \"gt1030_2gb\" ; inline comment\n";
        let cfg2 = parse_config(semi).expect("semicolon comments must be supported");
        assert_eq!(cfg2.profile.id, "gt1030_2gb");
    }

    #[test]
    fn ensure_default_config_creates_once_without_overwriting() {
        let dir = std::env::temp_dir().join("dxgi_spoof_autogen_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(ensure_default_config_in_dir(&dir).unwrap());
        let ini_path = dir.join(CONFIG_FILE_NAME);
        let written = fs::read_to_string(&ini_path).unwrap();
        assert!(written.contains("gtx960_4gb"));
        assert!(written.contains("gtx970_4gb"));
        assert!(written.contains("gtx1050ti_4gb"));
        assert!(written.contains("gtx1060_mobile"));
        assert!(written.contains("gt1030_2gb"));
        assert_eq!(parse_config(&written).unwrap().profile.id, "gtx960_4gb");

        fs::write(&ini_path, "profile = \"gt1030_2gb\"\n").unwrap();
        assert!(!ensure_default_config_in_dir(&dir).unwrap());
        assert_eq!(fs::read_to_string(&ini_path).unwrap(), "profile = \"gt1030_2gb\"\n");

        // Legacy `gpu_spoof.toml` alone must also prevent auto-generating `gpu_spoof.ini`.
        fs::remove_file(&ini_path).unwrap();
        let legacy_path = dir.join(LEGACY_CONFIG_FILE_NAME);
        fs::write(&legacy_path, "profile = \"gtx970_4gb\"\n").unwrap();
        assert!(!ensure_default_config_in_dir(&dir).unwrap());
        assert!(!ini_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
