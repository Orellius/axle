//! Ghost Display additive RPC types, methods, and error codes (decision 0006).

use serde::{Deserialize, Serialize};

use crate::{Rect, WindowSel};

// ---------- ghost_display (additive RPCs, decision 0006) ----------

pub mod ghost_method {
    pub const CREATE: &str = "ghost_display.create";
    pub const ATTACH: &str = "ghost_display.attach";
    pub const DETACH: &str = "ghost_display.detach";
    pub const DESTROY: &str = "ghost_display.destroy";
    pub const STATUS: &str = "ghost_display.status";
}

pub mod ghost_codes {
    /// `CGVirtualDisplay` runtime classes or selectors are unavailable on this host OS.
    pub const UNSUPPORTED: i32 = 14;
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hi_dpi: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_hz: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostAttachedWindow {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub original_display_id: u32,
    pub original_frame: Rect,
    pub ghost_display_id: u32,
    pub attached_frame: Rect,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayInfo {
    pub display_id: u32,
    pub name: String,
    pub bounds: Rect,
    pub scale: f64,
    pub hi_dpi: bool,
    pub refresh_hz: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached_windows: Vec<GhostAttachedWindow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayAttachParams {
    pub target: String,
    #[serde(default)]
    pub window: WindowSel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayAttachResult {
    pub attached: GhostAttachedWindow,
    pub display: GhostDisplayInfo,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayDetachParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default)]
    pub window: WindowSel,
    #[serde(default)]
    pub all: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GhostRestoredWindow {
    pub window_id: u32,
    pub pid: i32,
    pub restored_frame: Rect,
    /// True if the window was still alive and moved back; false if already closed.
    pub moved: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayDetachResult {
    pub restored: Vec<GhostRestoredWindow>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayDestroyParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayDestroyResult {
    pub destroyed_displays: Vec<u32>,
    pub restored_windows: Vec<GhostRestoredWindow>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GhostDisplayStatusResult {
    pub supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_reason: Option<String>,
    pub displays: Vec<GhostDisplayInfo>,
    pub attached: Vec<GhostAttachedWindow>,
    #[serde(default)]
    pub active_stream_watchers: usize,
    #[serde(default)]
    pub ocr_cache_hit_ratio: f64,
    #[serde(default)]
    pub ocr_area_savings_ratio: f64,
}

#[cfg(test)]
mod ghost_tests {
    use super::*;

    #[test]
    fn ghost_display_rpc_types_roundtrip() {
        let create = GhostDisplayCreateParams {
            name: Some("Axle Ghost".into()),
            width: Some(1920),
            height: Some(1080),
            hi_dpi: Some(true),
            refresh_hz: Some(60.0),
        };
        let v = serde_json::to_value(&create).unwrap();
        assert_eq!(
            serde_json::from_value::<GhostDisplayCreateParams>(v).unwrap(),
            create
        );

        // Empty JSON object deserializes cleanly with defaults (backward compatible).
        let def: GhostDisplayCreateParams = serde_json::from_str("{}").unwrap();
        assert_eq!(def, GhostDisplayCreateParams::default());

        let status = GhostDisplayStatusResult {
            supported: true,
            unsupported_reason: None,
            displays: vec![GhostDisplayInfo {
                display_id: 42,
                name: "Axle Ghost".into(),
                bounds: Rect::new(1920.0, 0.0, 1920.0, 1080.0),
                scale: 2.0,
                hi_dpi: true,
                refresh_hz: 60.0,
                attached_windows: vec![],
            }],
            attached: vec![],
            active_stream_watchers: 1,
            ocr_cache_hit_ratio: 0.75,
            ocr_area_savings_ratio: 0.88,
        };
        let s = serde_json::to_string(&status).unwrap();
        assert_eq!(
            serde_json::from_str::<GhostDisplayStatusResult>(&s).unwrap(),
            status
        );
    }
}
