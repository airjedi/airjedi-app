use bevy::prelude::*;
use bevy_egui::{egui, EguiPlugin};
use crate::tiles::{TileDownloadSettings, TileFormat};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use crate::aircraft::TrailRenderer;
use crate::theme::{AppTheme, ThemeRegistry};

const CONFIG_FILE: &str = "config.toml";

fn default_interpolation_enabled() -> bool {
    true
}

/// Available basemap styles for the map display
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BasemapStyle {
    #[default]
    CartoDark,
    CartoLight,
    OpenStreetMap,
    EsriSatellite,
}

impl BasemapStyle {
    /// Get the tile URL endpoint for this basemap style
    pub fn endpoint_url(&self) -> &'static str {
        match self {
            BasemapStyle::CartoDark => "https://basemaps.cartocdn.com/rastertiles/dark_all",
            BasemapStyle::CartoLight => "https://basemaps.cartocdn.com/rastertiles/light_all",
            BasemapStyle::OpenStreetMap => "https://tile.openstreetmap.org",
            BasemapStyle::EsriSatellite => {
                "https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile"
            }
        }
    }

    /// Get the display name for UI
    pub fn display_name(&self) -> &'static str {
        match self {
            BasemapStyle::CartoDark => "CartoDB Dark",
            BasemapStyle::CartoLight => "CartoDB Light",
            BasemapStyle::OpenStreetMap => "OpenStreetMap",
            BasemapStyle::EsriSatellite => "ESRI Satellite",
        }
    }

    /// Get the tile image format served by this basemap provider
    pub fn tile_format(&self) -> TileFormat {
        match self {
            BasemapStyle::EsriSatellite => TileFormat::Jpg,
            _ => TileFormat::Png,
        }
    }

    /// Whether this basemap uses /{z}/{y}/{x} instead of /{z}/{x}/{y}
    pub fn reverse_axes(&self) -> bool {
        matches!(self, BasemapStyle::EsriSatellite)
    }

    /// The native tile pixel size served by this provider.
    /// CartoDB supports @2x (512px) tiles. OSM and ESRI only serve 256px
    /// tiles regardless of the requested size.
    pub fn native_tile_pixels(&self) -> u32 {
        match self {
            BasemapStyle::CartoDark | BasemapStyle::CartoLight => 512,
            BasemapStyle::OpenStreetMap | BasemapStyle::EsriSatellite => 256,
        }
    }

    /// Whether this provider supports the @2x size postfix in URLs.
    pub fn supports_retina(&self) -> bool {
        matches!(self, BasemapStyle::CartoDark | BasemapStyle::CartoLight)
    }

    /// Whether this provider uses file extensions in tile URLs.
    /// ESRI MapServer tiles have no extension.
    pub fn uses_extension_in_url(&self) -> bool {
        !matches!(self, BasemapStyle::EsriSatellite)
    }

    /// Placeholder color shown for 1-2 frames while a tile texture loads
    /// from disk to GPU. Matches the basemap's average background color
    /// so the loading flash is invisible.
    pub fn placeholder_color(&self) -> [f32; 3] {
        match self {
            BasemapStyle::CartoDark => [0.08, 0.08, 0.10],
            BasemapStyle::CartoLight => [0.88, 0.87, 0.84],
            BasemapStyle::OpenStreetMap => [0.91, 0.90, 0.87],
            BasemapStyle::EsriSatellite => [0.12, 0.15, 0.10],
        }
    }

    /// Short identifier for cache directory naming.
    pub fn cache_key(&self) -> &'static str {
        match self {
            // Don't reuse tiles cached while Carto served API-key-required watermarks.
            BasemapStyle::CartoDark => "carto-dark-v2",
            BasemapStyle::CartoLight => "carto-light-v2",
            BasemapStyle::OpenStreetMap => "osm",
            BasemapStyle::EsriSatellite => "esri-satellite",
        }
    }

    /// Get all available styles
    pub fn all() -> &'static [BasemapStyle] {
        &[
            BasemapStyle::CartoDark,
            BasemapStyle::CartoLight,
            BasemapStyle::OpenStreetMap,
            BasemapStyle::EsriSatellite,
        ]
    }
}

#[derive(Resource, Serialize, Deserialize, Clone, Debug)]
pub struct AppConfig {
    /// Fusion Agent connection configuration. When enabled, direct receiver
    /// feeds (SBS-1, BEAST, RTL-SDR) have their enabled states saved and are
    /// disabled until the agent connection is turned off.
    #[serde(default)]
    pub agent: AgentConnectionConfig,
    /// ADS-B data feeds (SBS-1, BEAST, etc.)
    #[serde(default = "default_feeds")]
    pub feeds: Vec<FeedSourceConfig>,
    /// Optional readsb/ultrafeeder NDJSON enrichment sources (position
    /// source, NIC/RC), independent of the feeds above.
    #[serde(default)]
    pub enrichment_sources: Vec<EnrichmentSourceConfig>,
    pub map: MapConfig,
    #[serde(default)]
    pub overlays: OverlayConfig,
    #[serde(default)]
    pub trails: TrailsConfig,
    #[serde(default)]
    pub bookmarks: BookmarksConfig,
    #[serde(default)]
    pub appearance: AppearanceConfig,
    #[serde(default)]
    pub data_ingest: DataIngestConfig,
    #[serde(default = "default_interpolation_enabled")]
    pub interpolation_enabled: bool,
    #[serde(default)]
    pub companion_display: CompanionDisplayConfig,
}

fn default_companion_scale() -> f32 {
    1.75
}

/// How projecting a pane to the companion display affects the main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CompanionProjectionMode {
    /// Hide the projected pane from the main dock while active; auto-return on close/unplug.
    #[default]
    Move,
    /// Keep the projected pane visible in both the main dock and the companion display.
    Mirror,
}

impl CompanionProjectionMode {
    pub fn label(&self) -> &'static str {
        match self {
            CompanionProjectionMode::Move => "Move (pop-out)",
            CompanionProjectionMode::Mirror => "Mirror (keep in both)",
        }
    }
}

/// Configuration for projecting a pane fullscreen to a secondary mini display
/// (e.g. Tobenone USB-C mini display dock).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CompanionDisplayConfig {
    /// Automatically re-open the last projected pane when the target display connects.
    #[serde(default = "default_true")]
    pub auto_connect: bool,
    /// Move (pop-out) vs Mirror (OBS-style) behavior in the main window.
    #[serde(default)]
    pub mode: CompanionProjectionMode,
    /// Preferred target monitor EDID `vendor:product` hex string (e.g. `"48f4:5211"`).
    ///
    /// `None` means auto-select the first secondary display. Keep the default
    /// `None`: a hardcoded default EDID would resurrect a stale device ID when
    /// the user selects "Auto" (which serializes as an omitted key) and the
    /// config is reloaded.
    #[serde(default)]
    pub target_edid: Option<String>,
    /// Optional fallback monitor name substring when EDID is unavailable.
    #[serde(default)]
    pub target_name: Option<String>,
    /// Independent egui zoom factor for the companion window (`1.0..=3.0`).
    #[serde(default = "default_companion_scale")]
    pub ui_scale: f32,
    /// Last projected pane, persisted across sessions and display hot-plugs.
    #[serde(default)]
    pub projected_pane: Option<crate::dock::DockPane>,
    /// Whether to show the compact header bar on the companion display.
    #[serde(default = "default_true")]
    pub show_header: bool,
}

impl Default for CompanionDisplayConfig {
    fn default() -> Self {
        Self {
            auto_connect: true,
            mode: CompanionProjectionMode::Move,
            target_edid: None,
            target_name: None,
            ui_scale: default_companion_scale(),
            projected_pane: None,
            show_header: true,
        }
    }
}

fn default_agent_endpoint() -> String {
    std::env::var("AIRJEDI_THIN_AGENT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1:5599".to_string())
}

/// Named optional Fusion Agent source selectable in the Data Sources UI.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentSourceConfig {
    /// Stable identifier for this agent source (survives renames).
    #[serde(default = "generate_feed_id")]
    pub id: String,
    /// User-friendly name (e.g. "AirJedi Pi" or "WOPR (worker-0)").
    pub name: String,
    /// Agent endpoint in `host:port` format.
    pub endpoint: String,
}

/// Configuration for the remote/headless Fusion Agent connection.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentConnectionConfig {
    /// Whether the Fusion Agent connection is active.
    #[serde(default)]
    pub enabled: bool,
    /// Active agent endpoint in `host:port` format.
    #[serde(default = "default_agent_endpoint")]
    pub endpoint: String,
    /// Optional saved Fusion Agent sources to switch between in the UI.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<AgentSourceConfig>,
    /// Snapshot of per-feed `(feed_id -> enabled)` states captured before the
    /// agent was enabled, restored when the agent is disabled.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub saved_feed_states: HashMap<String, bool>,
}

impl Default for AgentConnectionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_agent_endpoint(),
            sources: Vec::new(),
            saved_feed_states: HashMap::new(),
        }
    }
}

impl AppConfig {
    /// Enable the Fusion Agent connection, saving the current enabled state of
    /// every direct feed before disabling them.
    pub fn enable_agent(&mut self) {
        if !self.agent.enabled {
            self.agent.saved_feed_states = self
                .feeds
                .iter()
                .map(|feed| (feed.id.clone(), feed.enabled))
                .collect();
            for feed in &mut self.feeds {
                feed.enabled = false;
            }
            self.agent.enabled = true;
        } else {
            // Ensure invariant: if already enabled, any feed still marked enabled
            // is recorded in saved_feed_states and disabled.
            for feed in &mut self.feeds {
                if feed.enabled {
                    self.agent
                        .saved_feed_states
                        .insert(feed.id.clone(), true);
                    feed.enabled = false;
                } else {
                    self.agent
                        .saved_feed_states
                        .entry(feed.id.clone())
                        .or_insert(false);
                }
            }
        }
    }

    /// Disable the Fusion Agent connection and restore each direct feed to the
    /// enabled state it had before the agent was enabled.
    pub fn disable_agent(&mut self) {
        if self.agent.enabled {
            self.agent.enabled = false;
            for feed in &mut self.feeds {
                if let Some(&was_enabled) = self.agent.saved_feed_states.get(&feed.id) {
                    feed.enabled = was_enabled;
                }
            }
            self.agent.saved_feed_states.clear();
        }
    }

    /// Returns whether a feed was enabled prior to enabling the agent (or its
    /// current `enabled` state when the agent is disabled).
    pub fn feed_saved_or_current_enabled(&self, feed: &FeedSourceConfig) -> bool {
        if self.agent.enabled {
            self.agent
                .saved_feed_states
                .get(&feed.id)
                .copied()
                .unwrap_or(feed.enabled)
        } else {
            feed.enabled
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OverlayConfig {
    pub show_airports: bool,
    pub show_runways: bool,
    pub show_navaids: bool,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            show_airports: true,
            show_runways: true,
            show_navaids: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TrailsConfig {
    pub enabled: bool,
    pub max_age_seconds: u64,
    /// Agent-owned history retention, independent of the visible trail age.
    #[serde(default = "TrailsConfig::default_history_retention_seconds")]
    pub history_retention_seconds: u64,
    /// Cadence used by the authoritative history recorder.
    #[serde(default = "TrailsConfig::default_history_sampling_interval_seconds")]
    pub history_sampling_interval_seconds: u64,
    #[serde(default)]
    pub renderer_2d: TrailRenderer,
    #[serde(default = "TrailsConfig::default_renderer_3d")]
    pub renderer_3d: TrailRenderer,
}

impl TrailsConfig {
    fn default_history_retention_seconds() -> u64 {
        30 * 60
    }

    fn default_history_sampling_interval_seconds() -> u64 {
        2
    }

    fn default_renderer_3d() -> TrailRenderer {
        TrailRenderer::MeshStrip
    }
}

impl Default for TrailsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_age_seconds: 300,
            history_retention_seconds: Self::default_history_retention_seconds(),
            history_sampling_interval_seconds: Self::default_history_sampling_interval_seconds(),
            renderer_2d: TrailRenderer::default(),
            renderer_3d: Self::default_renderer_3d(),
        }
    }
}

/// Bookmark for a specific aircraft by ICAO address
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AircraftBookmark {
    /// ICAO 24-bit address (hex string)
    pub icao: String,
    /// Optional callsign for display (may change between flights)
    pub callsign: Option<String>,
    /// User-defined note
    pub note: Option<String>,
}

/// Bookmark for a map location
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LocationBookmark {
    /// Display name for this location
    pub name: String,
    /// Latitude in degrees
    pub latitude: f64,
    /// Longitude in degrees
    pub longitude: f64,
    /// Zoom level
    pub zoom: u8,
}

/// Bookmarks configuration
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct BookmarksConfig {
    /// Bookmarked aircraft
    #[serde(default)]
    pub aircraft: Vec<AircraftBookmark>,
    /// Bookmarked locations
    #[serde(default)]
    pub locations: Vec<LocationBookmark>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AppearanceConfig {
    pub theme: String,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            theme: "Catppuccin Mocha".to_string(),
        }
    }
}

/// Protocol type for an ADS-B data feed.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedProtocol {
    /// BaseStation/SBS-1 CSV format (typically port 30003)
    Sbs1,
    /// BEAST binary format (typically port 30005)
    Beast,
    /// Direct SDR reception (RTL-SDR or other supported hardware)
    RtlSdr,
}

impl FeedProtocol {
    pub const ALL: &'static [FeedProtocol] = &[
        FeedProtocol::Sbs1,
        FeedProtocol::Beast,
        FeedProtocol::RtlSdr,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Sbs1 => "SBS-1 (BaseStation)",
            Self::Beast => "BEAST (Binary)",
            Self::RtlSdr => "RTL-SDR (Direct)",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Sbs1 => 30003,
            Self::Beast => 30005,
            Self::RtlSdr => 0,
        }
    }

    pub fn uses_endpoint(self) -> bool {
        !matches!(self, Self::RtlSdr)
    }
}

impl Default for FeedProtocol {
    fn default() -> Self {
        Self::Sbs1
    }
}

impl std::fmt::Display for FeedProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display_name())
    }
}

/// Configuration for a single ADS-B data feed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FeedSourceConfig {
    /// Stable identifier for this feed (survives renames).
    #[serde(default = "generate_feed_id")]
    pub id: String,
    /// User-friendly name for this feed.
    pub name: String,
    /// Connection endpoint in host:port format (ignored for SDR protocols).
    pub endpoint: String,
    /// Protocol type (SBS-1, BEAST, or RTL-SDR).
    #[serde(default)]
    pub protocol: FeedProtocol,
    /// Whether this feed is active.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// SDR device index (RTL-SDR only, default 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_index: Option<usize>,
    /// SDR gain setting: "auto" or a dB value like "49.6" (RTL-SDR only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gain: Option<String>,
    /// SDR sample rate in Hz (RTL-SDR only, default 2400000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    /// Geographic location of this receiver (latitude, longitude).
    /// Used for coverage calculations and distance filtering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiver_location: Option<(f64, f64)>,
}

/// Configuration for a readsb/ultrafeeder NDJSON enrichment source
/// (`--net-json-port`), used to annotate aircraft with position-source
/// (ADS-B vs MLAT) and accuracy info. Looked up globally by ICAO across all
/// configured sources — independent of which feed decoded a given
/// aircraft, since MLAT-vs-ADS-B provenance isn't tied to any one Beast
/// connection.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct EnrichmentSourceConfig {
    /// Stable identifier for this source (survives renames).
    #[serde(default = "generate_feed_id")]
    pub id: String,
    /// User-friendly name for this source.
    pub name: String,
    /// Connection endpoint in host:port format.
    pub endpoint: String,
    /// Whether this source is active.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

pub fn new_feed_id() -> String {
    generate_feed_id()
}

fn generate_feed_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let pid = std::process::id();
    format!("{:08x}{:04x}", nanos, pid & 0xFFFF)
}

fn default_true() -> bool {
    true
}

fn default_feeds() -> Vec<FeedSourceConfig> {
    vec![FeedSourceConfig {
        id: generate_feed_id(),
        name: "Default".to_string(),
        endpoint: "192.168.1.10:30003".to_string(),
        protocol: FeedProtocol::Sbs1,
        enabled: true,
        device_index: None,
        gain: None,
        sample_rate: None,
        receiver_location: None,
    }]
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MapConfig {
    pub default_latitude: f64,
    pub default_longitude: f64,
    pub default_zoom: u8,
    #[serde(default)]
    pub basemap_style: BasemapStyle,
}

/// Configuration for a single data ingest provider.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProviderConfig {
    pub enabled: bool,
    /// Cron schedule (6-field: sec min hour dom month dow).
    pub schedule: String,
    /// Optional API key / client_id for providers that require auth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Optional API secret / client_secret for providers that require auth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_secret: Option<String>,
}

/// Data ingest configuration with per-provider settings.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DataIngestConfig {
    #[serde(default = "DataIngestConfig::default_metar")]
    pub metar: ProviderConfig,
    #[serde(default = "DataIngestConfig::default_taf")]
    pub taf: ProviderConfig,
    #[serde(default = "DataIngestConfig::default_ourairports")]
    pub ourairports: ProviderConfig,
    #[serde(default = "DataIngestConfig::default_faa_nasr")]
    pub faa_nasr: ProviderConfig,
    #[serde(default = "DataIngestConfig::default_openaip")]
    pub openaip: ProviderConfig,
    #[serde(default = "DataIngestConfig::default_notam")]
    pub notam: ProviderConfig,
    #[serde(default = "DataIngestConfig::default_tfr")]
    pub tfr: ProviderConfig,
    #[serde(default = "DataIngestConfig::default_faa_airspace")]
    pub faa_airspace: ProviderConfig,
}

impl DataIngestConfig {
    fn default_metar() -> ProviderConfig {
        ProviderConfig {
            enabled: true,
            schedule: "0 */5 * * * *".into(),
            api_key: None,
            api_secret: None,
        }
    }
    fn default_taf() -> ProviderConfig {
        ProviderConfig {
            enabled: true,
            schedule: "0 */15 * * * *".into(),
            api_key: None,
            api_secret: None,
        }
    }
    fn default_ourairports() -> ProviderConfig {
        ProviderConfig {
            enabled: true,
            schedule: "0 0 3 * * *".into(),
            api_key: None,
            api_secret: None,
        }
    }
    fn default_faa_nasr() -> ProviderConfig {
        ProviderConfig {
            enabled: false,
            schedule: "0 0 4 * * *".into(),
            api_key: None,
            api_secret: None,
        }
    }
    fn default_openaip() -> ProviderConfig {
        ProviderConfig {
            enabled: false,
            schedule: "0 0 4 * * *".into(),
            api_key: None,
            api_secret: None,
        }
    }
    fn default_notam() -> ProviderConfig {
        ProviderConfig {
            enabled: false,
            schedule: "0 */30 * * * *".into(),
            api_key: None,
            api_secret: None,
        }
    }
    fn default_tfr() -> ProviderConfig {
        ProviderConfig {
            enabled: true,
            schedule: "0 */15 * * * *".into(),
            api_key: None,
            api_secret: None,
        }
    }
    fn default_faa_airspace() -> ProviderConfig {
        ProviderConfig {
            enabled: true,
            schedule: "0 0 4 * * *".into(),
            api_key: None,
            api_secret: None,
        }
    }
}

impl Default for DataIngestConfig {
    fn default() -> Self {
        Self {
            metar: Self::default_metar(),
            taf: Self::default_taf(),
            ourairports: Self::default_ourairports(),
            faa_nasr: Self::default_faa_nasr(),
            openaip: Self::default_openaip(),
            notam: Self::default_notam(),
            tfr: Self::default_tfr(),
            faa_airspace: Self::default_faa_airspace(),
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            agent: AgentConnectionConfig::default(),
            feeds: default_feeds(),
            enrichment_sources: Vec::new(),
            map: MapConfig {
                default_latitude: 37.6872,
                default_longitude: -97.3301,
                default_zoom: 10,
                basemap_style: BasemapStyle::default(),
            },
            overlays: OverlayConfig::default(),
            trails: TrailsConfig::default(),
            bookmarks: BookmarksConfig::default(),
            appearance: AppearanceConfig::default(),
            data_ingest: DataIngestConfig::default(),
            interpolation_enabled: true,
            companion_display: CompanionDisplayConfig::default(),
        }
    }
}

fn config_path() -> PathBuf {
    let dir = crate::paths::config_dir();
    crate::paths::ensure_dir(&dir);
    dir.join(CONFIG_FILE)
}

pub fn load_config() -> AppConfig {
    let path = config_path();
    let mut config = if path.exists() {
        match fs::read_to_string(&path) {
            Ok(contents) => match toml::from_str::<AppConfig>(&contents) {
                Ok(mut parsed) => {
                    info!("Loaded config from {:?}", path);
                    // If the config didn't have an explicit [agent] block yet and
                    // AIRJEDI_THIN_AGENT is set, seed the agent connection and snapshot
                    // current feed states.
                    if !contents.contains("[agent]") {
                        if let Ok(env_agent) = std::env::var("AIRJEDI_THIN_AGENT") {
                            let trimmed = env_agent.trim();
                            if !trimmed.is_empty() {
                                parsed.agent.endpoint = trimmed.to_string();
                                parsed.enable_agent();
                            }
                        }
                    } else if parsed.agent.enabled {
                        // Ensure invariant: if agent is enabled in config, any feed
                        // still marked enabled is saved in saved_feed_states and disabled.
                        parsed.enable_agent();
                    }
                    return parsed;
                }
                Err(e) => {
                    warn!("Failed to parse config: {}, using defaults", e);
                    AppConfig::default()
                }
            },
            Err(e) => {
                warn!("Failed to read config: {}, using defaults", e);
                AppConfig::default()
            }
        }
    } else {
        AppConfig::default()
    };

    if let Ok(env_agent) = std::env::var("AIRJEDI_THIN_AGENT") {
        let trimmed = env_agent.trim();
        if !trimmed.is_empty() {
            config.agent.endpoint = trimmed.to_string();
            config.enable_agent();
        }
    }

    save_config(&config);
    config
}

pub fn save_config(config: &AppConfig) {
    #[cfg(test)]
    if !crate::paths::is_initialized() {
        return;
    }
    let path = config_path();
    match toml::to_string_pretty(config) {
        Ok(contents) => {
            if let Err(e) = fs::write(&path, contents) {
                error!("Failed to write config: {}", e);
            } else {
                info!("Saved config to {:?}", path);
            }
        }
        Err(e) => {
            error!("Failed to serialize config: {}", e);
        }
    }
}

#[derive(Resource, Default)]
pub struct SettingsUiState {
    pub open: bool,
    pub default_latitude: String,
    pub default_longitude: String,
    pub default_zoom: String,
    // Map settings
    pub basemap_style: BasemapStyle,
    // Overlay settings
    pub show_airports: bool,
    pub show_runways: bool,
    pub show_navaids: bool,
    // Trail settings
    pub trails_enabled: bool,
    pub trails_max_age: String,
    pub history_retention_seconds: u64,
    pub history_sampling_interval_seconds: u64,
    pub trails_renderer_2d: TrailRenderer,
    pub trails_renderer_3d: TrailRenderer,
    pub data_ingest: DataIngestConfig,
    pub interpolation_enabled: bool,
    pub error_message: Option<String>,
    pub layout_reset_requested: bool,
}

impl SettingsUiState {
    pub fn populate_from_config(&mut self, config: &AppConfig) {
        self.default_latitude = config.map.default_latitude.to_string();
        self.default_longitude = config.map.default_longitude.to_string();
        self.default_zoom = config.map.default_zoom.to_string();
        // Map settings
        self.basemap_style = config.map.basemap_style;
        // Overlay settings
        self.show_airports = config.overlays.show_airports;
        self.show_runways = config.overlays.show_runways;
        self.show_navaids = config.overlays.show_navaids;
        // Trail settings
        self.trails_enabled = config.trails.enabled;
        self.trails_max_age = config.trails.max_age_seconds.to_string();
        self.history_retention_seconds = config.trails.history_retention_seconds;
        self.history_sampling_interval_seconds = config.trails.history_sampling_interval_seconds;
        self.trails_renderer_2d = config.trails.renderer_2d;
        self.trails_renderer_3d = config.trails.renderer_3d;
        self.data_ingest = config.data_ingest.clone();
        self.interpolation_enabled = config.interpolation_enabled;
        self.error_message = None;
    }

    pub fn validate_and_build(
        &self,
        current_feeds: &[FeedSourceConfig],
        current_enrichment_sources: &[EnrichmentSourceConfig],
    ) -> Result<AppConfig, String> {
        // Validate latitude
        let lat: f64 = self
            .default_latitude
            .trim()
            .parse()
            .map_err(|_| "Latitude must be a number")?;
        if lat < -90.0 || lat > 90.0 {
            return Err("Latitude must be -90 to 90".to_string());
        }

        // Validate longitude
        let lon: f64 = self
            .default_longitude
            .trim()
            .parse()
            .map_err(|_| "Longitude must be a number")?;
        if lon < -180.0 || lon > 180.0 {
            return Err("Longitude must be -180 to 180".to_string());
        }

        // Validate zoom
        let zoom: u8 = self
            .default_zoom
            .trim()
            .parse()
            .map_err(|_| "Zoom must be a number")?;
        if zoom > 19 {
            return Err("Zoom must be 0-19".to_string());
        }

        // Validate trails max age
        let trails_max_age: u64 = self
            .trails_max_age
            .trim()
            .parse()
            .map_err(|_| "Trail max age must be a number")?;
        if trails_max_age < 30 || trails_max_age > 3600 {
            return Err("Trail max age must be 30-3600 seconds".to_string());
        }

        Ok(AppConfig {
            agent: AgentConnectionConfig::default(),
            feeds: current_feeds.to_vec(),
            enrichment_sources: current_enrichment_sources.to_vec(),
            map: MapConfig {
                default_latitude: lat,
                default_longitude: lon,
                default_zoom: zoom,
                basemap_style: self.basemap_style,
            },
            overlays: OverlayConfig {
                show_airports: self.show_airports,
                show_runways: self.show_runways,
                show_navaids: self.show_navaids,
            },
            trails: TrailsConfig {
                enabled: self.trails_enabled,
                max_age_seconds: trails_max_age,
                history_retention_seconds: self
                    .history_retention_seconds
                    .max(1),
                history_sampling_interval_seconds: self
                    .history_sampling_interval_seconds
                    .max(1),
                renderer_2d: self.trails_renderer_2d,
                renderer_3d: self.trails_renderer_3d,
            },
            bookmarks: BookmarksConfig::default(),
            appearance: AppearanceConfig::default(),
            data_ingest: self.data_ingest.clone(),
            interpolation_enabled: self.interpolation_enabled,
            companion_display: CompanionDisplayConfig::default(),
        })
    }
}

/// Whether a connected monitor is the one the user pinned in config.
fn monitor_matches_config(
    mon: &crate::companion_display::DetectedMonitor,
    cfg: &CompanionDisplayConfig,
) -> bool {
    match (&cfg.target_edid, &cfg.target_name) {
        (Some(edid), _) => mon.edid_key.as_deref() == Some(edid.as_str()),
        (None, Some(name)) => &mon.display_name == name,
        (None, None) => false,
    }
}

/// Human-readable label for a connected monitor in the target-display picker.
fn monitor_choice_label(
    mon: &crate::companion_display::DetectedMonitor,
    state: &crate::companion_display::CompanionDisplayState,
) -> String {
    let mut label = format!(
        "{} ({}x{}",
        mon.display_name, mon.physical_width, mon.physical_height
    );
    if (mon.scale_factor - 1.0).abs() > 0.01 {
        label.push_str(&format!(" @{:.0}x", mon.scale_factor));
    }
    if let Some(ref edid) = mon.edid_key {
        label.push_str(&format!(", EDID {}", edid));
    }
    label.push(')');
    if state.matched_monitor.as_ref().map(|m| m.entity) == Some(mon.entity) {
        label.push_str(" — current");
    }
    label
}

/// Renders the settings pane content into a bare `&mut egui::Ui`.
/// This is used by the docking system (egui_tiles) to render settings
/// content inside a managed pane, without the SidePanel wrapper.
pub fn render_settings_pane_content(
    ui: &mut egui::Ui,
    ui_state: &mut SettingsUiState,
    app_config: &mut AppConfig,
    app_theme: &mut AppTheme,
    theme_registry: &ThemeRegistry,
    companion: Option<&mut crate::companion_display::CompanionDisplayState>,
) {
    ui.heading("Settings");
    ui.separator();

    // Theme section
    ui.collapsing("Theme", |ui| {
        let current_name = app_theme.name().to_string();
        egui::ComboBox::from_id_salt("theme_selector")
            .selected_text(&current_name)
            .show_ui(ui, |ui| {
                for name in theme_registry.names() {
                    let selected = current_name == name;
                    if ui.selectable_label(selected, name).clicked() {
                        if let Some(new_theme) = theme_registry.get(name) {
                            *app_theme = new_theme;
                        }
                    }
                }
            });
    });

    ui.add_space(12.0);

    // Map section
    ui.collapsing("Map Defaults", |ui| {
        ui.label("Basemap Style:");
        egui::ComboBox::from_id_salt("basemap_style")
            .selected_text(ui_state.basemap_style.display_name())
            .show_ui(ui, |ui| {
                for style in BasemapStyle::all() {
                    ui.selectable_value(&mut ui_state.basemap_style, *style, style.display_name());
                }
            });
        ui.add_space(8.0);

        ui.label("Default Latitude:");
        ui.text_edit_singleline(&mut ui_state.default_latitude);
        ui.add_space(8.0);

        ui.label("Default Longitude:");
        ui.text_edit_singleline(&mut ui_state.default_longitude);
        ui.add_space(8.0);

        ui.label("Default Zoom (0-19):");
        ui.text_edit_singleline(&mut ui_state.default_zoom);
    });

    ui.add_space(12.0);

    // Overlays section
    ui.collapsing("Overlays", |ui| {
        ui.checkbox(&mut ui_state.show_airports, "Show Airports");
        ui.checkbox(&mut ui_state.show_runways, "Show Runways");
        ui.checkbox(&mut ui_state.show_navaids, "Show Navaids");
    });

    ui.add_space(12.0);

    // Aircraft section
    ui.collapsing("Aircraft", |ui| {
        ui.checkbox(&mut ui_state.interpolation_enabled, "Smooth Interpolation");
        ui.label(
            egui::RichText::new(
                "Predict aircraft positions between ADS-B updates for smooth motion",
            )
            .size(10.0)
            .color(egui::Color32::GRAY),
        );
    });

    ui.add_space(12.0);

    // Trails section
    ui.collapsing("Flight Trails", |ui| {
        ui.checkbox(&mut ui_state.trails_enabled, "Enable Trails");
        ui.add_space(8.0);
        ui.add_enabled_ui(ui_state.trails_enabled, |ui| {
            ui.label("Max Age (seconds):");
            ui.text_edit_singleline(&mut ui_state.trails_max_age);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label("2D Renderer:");
                egui::ComboBox::from_id_salt("trail_renderer_2d")
                    .selected_text(ui_state.trails_renderer_2d.to_string())
                    .show_ui(ui, |ui| {
                        for &r in TrailRenderer::ALL {
                            ui.selectable_value(&mut ui_state.trails_renderer_2d, r, r.to_string());
                        }
                    });
            });
            ui.horizontal(|ui| {
                ui.label("3D Renderer:");
                egui::ComboBox::from_id_salt("trail_renderer_3d")
                    .selected_text(ui_state.trails_renderer_3d.to_string())
                    .show_ui(ui, |ui| {
                        for &r in TrailRenderer::ALL {
                            ui.selectable_value(&mut ui_state.trails_renderer_3d, r, r.to_string());
                        }
                    });
            });
        });
    });

    ui.add_space(12.0);

    // Layout section
    ui.collapsing("Layout", |ui| {
        if ui.button("Reset Dock Layout").clicked() {
            ui_state.layout_reset_requested = true;
        }
        ui.label(
            egui::RichText::new("Restores all panels to their default positions")
                .size(10.0)
                .color(egui::Color32::GRAY),
        );
    });

    ui.add_space(12.0);

    // Companion Display section (live-applied & saved)
    ui.collapsing("Companion Display", |ui| {
        let mut changed = false;
        let cd = &mut app_config.companion_display;

        if let Some(companion) = companion {
            let status_text = if let Some(ref target) = companion.matched_monitor {
                format!(
                    "Connected: {} ({}x{}{})",
                    target.display_name,
                    target.physical_width,
                    target.physical_height,
                    target
                        .edid_key
                        .as_ref()
                        .map(|e| format!(", EDID {}", e))
                        .unwrap_or_default()
                )
            } else {
                "No matching secondary display detected".to_string()
            };
            ui.label(
                egui::RichText::new(status_text)
                    .size(11.0)
                    .color(if companion.matched_monitor.is_some() {
                        egui::Color32::from_rgb(120, 210, 140)
                    } else {
                        egui::Color32::GRAY
                    }),
            );
            ui.add_space(6.0);

            // Target monitor picker. Options are derived live from the connected
            // displays so a device that is no longer attached can never be picked.
            ui.horizontal(|ui| {
                ui.label("Target Display:");
                let current_label = if cd.target_edid.is_none() && cd.target_name.is_none() {
                    "Auto (first secondary display)".to_string()
                } else {
                    companion
                        .available_monitors
                        .iter()
                        .find(|mon| monitor_matches_config(mon, cd))
                        .map(|mon| monitor_choice_label(mon, companion))
                        .unwrap_or_else(|| match (&cd.target_edid, &cd.target_name) {
                            (Some(edid), _) => format!("EDID {} (disconnected)", edid),
                            (None, Some(name)) => format!("{} (disconnected)", name),
                            (None, None) => "Auto (first secondary display)".to_string(),
                        })
                };
                egui::ComboBox::from_id_salt("companion_target_display")
                    .selected_text(current_label)
                    .show_ui(ui, |ui| {
                        let auto_selected = cd.target_edid.is_none() && cd.target_name.is_none();
                        if ui
                            .selectable_label(auto_selected, "Auto (first secondary display)")
                            .clicked()
                        {
                            cd.target_edid = None;
                            cd.target_name = None;
                            changed = true;
                        }

                        let secondaries: Vec<_> = companion
                            .available_monitors
                            .iter()
                            .filter(|mon| !mon.is_primary)
                            .collect();
                        for mon in &secondaries {
                            let selected = monitor_matches_config(mon, cd);
                            if ui
                                .selectable_label(selected, monitor_choice_label(mon, companion))
                                .clicked()
                            {
                                if let Some(ref edid) = mon.edid_key {
                                    cd.target_edid = Some(edid.clone());
                                    cd.target_name = None;
                                } else {
                                    cd.target_edid = None;
                                    cd.target_name = Some(mon.display_name.clone());
                                }
                                changed = true;
                            }
                        }
                        if secondaries.is_empty() {
                            ui.label(
                                egui::RichText::new("No secondary displays connected")
                                    .size(11.0)
                                    .color(egui::Color32::GRAY),
                            );
                        }
                    });
            });
            ui.add_space(6.0);

            // Projection mode (Move vs Mirror)
            ui.horizontal(|ui| {
                ui.label("Main Window Mode:");
                egui::ComboBox::from_id_salt("companion_projection_mode")
                    .selected_text(cd.mode.label())
                    .show_ui(ui, |ui| {
                        for mode in [
                            CompanionProjectionMode::Move,
                            CompanionProjectionMode::Mirror,
                        ] {
                            if ui
                                .selectable_value(&mut cd.mode, mode, mode.label())
                                .changed()
                            {
                                changed = true;
                            }
                        }
                    });
            });
            ui.add_space(6.0);

            // Independent UI scale slider for 5" 1080p legibility
            ui.horizontal(|ui| {
                ui.label("UI Scale:");
                if ui
                    .add(
                        egui::Slider::new(&mut cd.ui_scale, 1.0..=3.0)
                            .step_by(0.05)
                            .suffix("x"),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.add_space(4.0);

            if ui
                .checkbox(&mut cd.auto_connect, "Auto-project last pane on plug-in")
                .changed()
            {
                changed = true;
            }
            if ui
                .checkbox(&mut cd.show_header, "Show header bar on companion display")
                .changed()
            {
                changed = true;
            }
            ui.add_space(6.0);

            // Quick project / return controls
            ui.horizontal(|ui| {
                let active_label = companion
                    .projected_pane
                    .filter(|_| companion.is_window_open())
                    .map(|p| p.display_name())
                    .unwrap_or("None");
                ui.label("Projected Pane:");
                egui::ComboBox::from_id_salt("companion_projected_pane")
                    .selected_text(active_label)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(!companion.is_window_open(), "None (Off)")
                            .clicked()
                        {
                            companion.request_close();
                            cd.projected_pane = None;
                            changed = true;
                        }
                        for &pane in crate::dock::DockPane::PROJECTABLE {
                            let selected = companion.is_window_open()
                                && companion.projected_pane == Some(pane);
                            if ui
                                .add_enabled(
                                    companion.has_target_display(),
                                    egui::Button::selectable(selected, pane.display_name()),
                                )
                                .clicked()
                            {
                                companion.request_project(pane);
                                cd.projected_pane = Some(pane);
                                changed = true;
                            }
                        }
                    });
            });
        } else {
            ui.label(
                egui::RichText::new("Companion display plugin not active.")
                    .size(11.0)
                    .color(egui::Color32::GRAY),
            );
        }

        if changed {
            save_config(app_config);
        }
    });

    ui.add_space(16.0);

    // Error message
    if let Some(ref error) = ui_state.error_message {
        ui.colored_label(egui::Color32::RED, error);
        ui.add_space(8.0);
    }

    // Buttons
    ui.horizontal(|ui| {
        if ui.button("Cancel").clicked() {
            ui_state.open = false;
            ui_state.error_message = None;
        }

        if ui.button("Save").clicked() {
            match ui_state.validate_and_build(&app_config.feeds, &app_config.enrichment_sources) {
                Ok(mut new_config) => {
                    new_config.agent = app_config.agent.clone();
                    new_config.bookmarks = app_config.bookmarks.clone();
                    new_config.companion_display = app_config.companion_display.clone();
                    new_config.appearance.theme = app_theme.name().to_string();
                    save_config(&new_config);
                    *app_config = new_config;
                    ui_state.open = false;
                    ui_state.error_message = None;
                    info!("Configuration saved");
                }
                Err(e) => {
                    ui_state.error_message = Some(e);
                }
            }
        }
    });
}

pub fn toggle_settings_panel(
    keyboard: Res<ButtonInput<KeyCode>>,
    mut ui_state: ResMut<SettingsUiState>,
    app_config: Res<AppConfig>,
) {
    if keyboard.just_pressed(KeyCode::Escape) {
        ui_state.open = !ui_state.open;
        if ui_state.open {
            ui_state.populate_from_config(&app_config);
        }
    }
}

/// System to sync config changes to render state resources
pub fn sync_config_to_render_states(
    app_config: Res<AppConfig>,
    mut airport_state: Option<ResMut<crate::aviation::AirportRenderState>>,
    mut runway_state: Option<ResMut<crate::aviation::RunwayRenderState>>,
    mut navaid_state: Option<ResMut<crate::aviation::NavaidRenderState>>,
    mut trail_config: Option<ResMut<crate::aircraft::TrailConfig>>,
) {
    if !app_config.is_changed() {
        return;
    }

    if let Some(ref mut state) = airport_state {
        state.show_airports = app_config.overlays.show_airports;
    }
    if let Some(ref mut state) = runway_state {
        state.show_runways = app_config.overlays.show_runways;
    }
    if let Some(ref mut state) = navaid_state {
        state.show_navaids = app_config.overlays.show_navaids;
    }
    if let Some(ref mut config) = trail_config {
        config.enabled = app_config.trails.enabled;
        config.max_age_seconds = app_config.trails.max_age_seconds;
        config.renderer_2d = app_config.trails.renderer_2d;
        config.renderer_3d = app_config.trails.renderer_3d;
    }
}

/// Resource to track the last applied basemap style for change detection
#[derive(Resource)]
pub struct CurrentBasemapState {
    pub style: BasemapStyle,
}

impl Default for CurrentBasemapState {
    fn default() -> Self {
        Self {
            style: BasemapStyle::default(),
        }
    }
}

/// System to detect basemap changes and update TileDownloadSettings
pub fn apply_basemap_changes(
    app_config: Res<AppConfig>,
    mut current_state: ResMut<CurrentBasemapState>,
    mut dl_settings: ResMut<TileDownloadSettings>,
) {
    if !app_config.is_changed() {
        return;
    }

    let new_style = app_config.map.basemap_style;
    if current_state.style != new_style {
        info!(
            "Basemap changed from {:?} to {:?}",
            current_state.style, new_style
        );
        current_state.style = new_style;
        dl_settings.endpoint = new_style.endpoint_url().to_string();
        dl_settings.tile_format = new_style.tile_format();
        dl_settings.reverse_axes = new_style.reverse_axes();
    }
}

pub struct ConfigPlugin;

impl Plugin for ConfigPlugin {
    fn build(&self, app: &mut App) {
        let config = load_config();
        let initial_basemap = CurrentBasemapState {
            style: config.map.basemap_style,
        };

        let registry = ThemeRegistry::new();
        let initial_theme = registry
            .get(&config.appearance.theme)
            .unwrap_or_else(|| registry.get("Nord Dark").unwrap());

        app.add_plugins(EguiPlugin::default())
            .insert_resource(config)
            .insert_resource(initial_basemap)
            .insert_resource(registry)
            .insert_resource(initial_theme)
            .init_resource::<SettingsUiState>()
            .add_systems(
                Update,
                (
                    toggle_settings_panel,
                    sync_config_to_render_states,
                    apply_basemap_changes,
                ),
            );
    }
}

#[cfg(test)]
mod enrichment_source_config_tests {
    use super::*;

    #[test]
    fn enrichment_sources_round_trip_through_toml() {
        let toml_str = r#"
            [[feeds]]
            id = "feed1"
            name = "Beast"
            endpoint = "airjedi.custine.com:30005"
            protocol = "Beast"
            enabled = true

            [[enrichment_sources]]
            id = "readsb-json-airjedi"
            name = "readsb JSON (airjedi.custine.com)"
            endpoint = "airjedi.custine.com:30047"
            enabled = true

            [map]
            default_latitude = 37.6872
            default_longitude = -97.3301
            default_zoom = 10
            basemap_style = "CartoDark"
        "#;

        let config: AppConfig = toml::from_str(toml_str).expect("should deserialize");
        assert_eq!(config.enrichment_sources.len(), 1);
        let source = &config.enrichment_sources[0];
        assert_eq!(source.name, "readsb JSON (airjedi.custine.com)");
        assert_eq!(source.endpoint, "airjedi.custine.com:30047");
        assert!(source.enabled);
    }

    #[test]
    fn missing_enrichment_sources_defaults_to_empty() {
        let toml_str = r#"
            [[feeds]]
            id = "feed1"
            name = "Beast"
            endpoint = "airjedi.custine.com:30005"
            protocol = "Beast"
            enabled = true

            [map]
            default_latitude = 37.6872
            default_longitude = -97.3301
            default_zoom = 10
            basemap_style = "CartoDark"
        "#;

        let config: AppConfig = toml::from_str(toml_str).expect("should deserialize");
        assert!(config.enrichment_sources.is_empty());
    }

    #[test]
    fn companion_auto_selection_survives_omitted_edid_key() {
        // Selecting "Auto" serializes `target_edid: None`, which TOML omits.
        // Reloading must stay in auto mode instead of resurrecting a stale
        // device EDID from a serde default.
        let toml_str = r#"
            [map]
            default_latitude = 37.6872
            default_longitude = -97.3301
            default_zoom = 10
            basemap_style = "CartoDark"

            [companion_display]
            auto_connect = true
            mode = "Move"
            ui_scale = 3.0
            show_header = true
        "#;

        let config: AppConfig = toml::from_str(toml_str).expect("should deserialize");
        assert_eq!(config.companion_display.target_edid, None);
        assert_eq!(config.companion_display.target_name, None);
    }

    #[test]
    fn companion_config_none_edid_round_trips() {
        let config = AppConfig::default();
        assert_eq!(config.companion_display.target_edid, None);
        let serialized = toml::to_string(&config).expect("serialize config");
        let reloaded: AppConfig = toml::from_str(&serialized).expect("deserialize config");
        assert_eq!(reloaded.companion_display.target_edid, None);
    }

    fn test_monitor(
        id: u64,
        name: &str,
        w: u32,
        h: u32,
        scale: f64,
        edid: Option<&str>,
    ) -> crate::companion_display::DetectedMonitor {
        crate::companion_display::DetectedMonitor {
            entity: Entity::from_bits(id),
            display_name: name.to_string(),
            physical_width: w,
            physical_height: h,
            physical_position: IVec2::ZERO,
            scale_factor: scale,
            is_primary: false,
            edid_key: edid.map(|s| s.to_string()),
        }
    }

    #[test]
    fn target_picker_matches_pinned_edid() {
        let mon = test_monitor(7, "JRP7007", 1920, 1080, 2.0, Some("2a50:7007"));
        let pinned = CompanionDisplayConfig {
            target_edid: Some("2a50:7007".to_string()),
            ..Default::default()
        };
        assert!(monitor_matches_config(&mon, &pinned));

        let other = CompanionDisplayConfig {
            target_edid: Some("48f4:5211".to_string()),
            ..Default::default()
        };
        assert!(!monitor_matches_config(&mon, &other));

        // Auto mode never highlights a specific entry.
        assert!(!monitor_matches_config(
            &mon,
            &CompanionDisplayConfig::default()
        ));
    }

    #[test]
    fn target_picker_matches_by_name_when_display_has_no_edid() {
        let mon = test_monitor(8, "Portable Panel", 1920, 1080, 1.0, None);
        let by_name = CompanionDisplayConfig {
            target_edid: None,
            target_name: Some("Portable Panel".to_string()),
            ..Default::default()
        };
        assert!(monitor_matches_config(&mon, &by_name));
    }

    #[test]
    fn target_picker_label_describes_display() {
        let mon = test_monitor(9, "JRP7007", 1920, 1080, 2.0, Some("2a50:7007"));
        let state = crate::companion_display::CompanionDisplayState::default();
        let label = monitor_choice_label(&mon, &state);
        assert!(label.contains("JRP7007"), "label was {label}");
        assert!(label.contains("1920x1080"), "label was {label}");
        assert!(label.contains("@2x"), "label was {label}");
        assert!(label.contains("EDID 2a50:7007"), "label was {label}");
        assert!(!label.contains("current"), "label was {label}");
    }

    #[test]
    fn target_picker_label_marks_current_display() {
        let mon = test_monitor(10, "JRP7007", 1920, 1080, 1.0, None);
        let mut state = crate::companion_display::CompanionDisplayState::default();
        state.matched_monitor = Some(mon.clone());
        let label = monitor_choice_label(&mon, &state);
        assert!(label.ends_with("— current"), "label was {label}");
        // A 1x display should not print a redundant @1x.
        assert!(!label.contains("@1x"), "label was {label}");
    }

    #[test]
    fn enabling_agent_saves_and_disables_feeds_and_disabling_restores_them() {
        let mut config = AppConfig {
            feeds: vec![
                FeedSourceConfig {
                    id: "beast-1".to_string(),
                    name: "Primary Beast".to_string(),
                    endpoint: "192.168.1.10:30005".to_string(),
                    protocol: FeedProtocol::Beast,
                    enabled: true,
                    device_index: None,
                    gain: None,
                    sample_rate: None,
                    receiver_location: None,
                },
                FeedSourceConfig {
                    id: "sbs-2".to_string(),
                    name: "Backup SBS-1".to_string(),
                    endpoint: "192.168.1.11:30003".to_string(),
                    protocol: FeedProtocol::Sbs1,
                    enabled: false,
                    device_index: None,
                    gain: None,
                    sample_rate: None,
                    receiver_location: None,
                },
            ],
            ..AppConfig::default()
        };

        config.enable_agent();
        assert!(config.agent.enabled);
        assert!(config.feeds.iter().all(|f| !f.enabled));
        assert_eq!(config.agent.saved_feed_states.get("beast-1"), Some(&true));
        assert_eq!(config.agent.saved_feed_states.get("sbs-2"), Some(&false));

        // Round-trip through TOML while agent is enabled
        let serialized = toml::to_string_pretty(&config).expect("serialize config");
        let mut reloaded: AppConfig = toml::from_str(&serialized).expect("deserialize config");
        assert!(reloaded.agent.enabled);
        assert!(reloaded.feeds.iter().all(|f| !f.enabled));
        assert_eq!(reloaded.agent.saved_feed_states.get("beast-1"), Some(&true));
        assert_eq!(reloaded.agent.saved_feed_states.get("sbs-2"), Some(&false));

        // Disabling agent restores the exact prior state
        reloaded.disable_agent();
        assert!(!reloaded.agent.enabled);
        assert!(reloaded.agent.saved_feed_states.is_empty());
        assert!(reloaded.feeds[0].enabled);
        assert!(!reloaded.feeds[1].enabled);
    }

    #[test]
    fn agent_sources_round_trip_through_toml() {
        let toml_str = r#"
            [agent]
            enabled = true
            endpoint = "192.168.1.10:5599"

            [[agent.sources]]
            id = "agent-pi"
            name = "AirJedi Pi"
            endpoint = "192.168.1.10:5599"

            [[agent.sources]]
            id = "agent-wopr"
            name = "WOPR (worker-0)"
            endpoint = "192.168.3.203:5599"

            [map]
            default_latitude = 37.6872
            default_longitude = -97.3301
            default_zoom = 10
            basemap_style = "CartoDark"
        "#;

        let config: AppConfig = toml::from_str(toml_str).expect("should deserialize");
        assert!(config.agent.enabled);
        assert_eq!(config.agent.endpoint, "192.168.1.10:5599");
        assert_eq!(config.agent.sources.len(), 2);
        assert_eq!(config.agent.sources[1].name, "WOPR (worker-0)");
        assert_eq!(config.agent.sources[1].endpoint, "192.168.3.203:5599");
    }
}
