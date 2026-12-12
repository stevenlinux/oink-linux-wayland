//! KDE Plasma output enumeration from `kscreen-doctor -j`.
//!
//! KScreen reports logical output geometry (`pos`/`size`) and the current mode
//! in physical pixels. Rotation values are the KScreen flags
//! `None=1, Left=2, Inverted=4, Right=8`; `Left` is a counter-clockwise turn,
//! so it maps to 270° clockwise.

use std::collections::BTreeMap;

use oink_foundation::{display::DisplayInfo, geom::Rect};

use super::{builtin_connector, virtual_name};
use crate::arrangement::{NativeConfiguration, NativeDisplay};

#[derive(serde::Deserialize)]
struct Root {
    #[serde(default)]
    outputs: Vec<Output>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Output {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    connected: bool,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    priority: i64,
    #[serde(default = "normal_rotation")]
    rotation: i64,
    #[serde(default)]
    pos: Option<Point>,
    #[serde(default)]
    size: Option<SizeJson>,
    #[serde(default, rename = "sizeMM")]
    size_mm: Option<SizeJson>,
    #[serde(default)]
    current_mode_id: Option<String>,
    #[serde(default)]
    clones: Vec<String>,
    #[serde(default)]
    modes: Vec<Mode>,
}

#[derive(serde::Deserialize, Default)]
struct Point {
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
}

#[derive(serde::Deserialize, Default)]
struct SizeJson {
    #[serde(default)]
    width: f64,
    #[serde(default)]
    height: f64,
}

#[derive(serde::Deserialize)]
struct Mode {
    id: String,
    size: SizeJson,
}

fn normal_rotation() -> i64 {
    1
}

/// KScreen rotation flag → clockwise degrees.
fn clockwise(rotation: i64) -> u16 {
    match rotation {
        2 => 270,
        4 => 180,
        8 => 90,
        _ => 0,
    }
}

pub(super) fn parse(bytes: &[u8]) -> Result<Vec<DisplayInfo>, String> {
    let root: Root = serde_json::from_slice(bytes).map_err(|error| format!("kscreen JSON: {error}"))?;
    let mut displays = Vec::new();
    let mut primary_seen = false;
    for output in root.outputs {
        if !output.connected || !output.enabled {
            continue;
        }
        let Some(pos) = output.pos else { continue };
        let Some(logical) = output.size else { continue };
        if logical.width <= 0.0 || logical.height <= 0.0 {
            continue;
        }
        let rotation = clockwise(output.rotation);
        let current = output
            .current_mode_id
            .as_deref()
            .and_then(|id| output.modes.iter().find(|mode| mode.id == id))
            .or_else(|| output.modes.first());
        let (mode_w, mode_h) = current
            .map(|mode| (mode.size.width.max(0.0), mode.size.height.max(0.0)))
            .unwrap_or((logical.width, logical.height));
        let (pixel_w, pixel_h) = super::rotated(mode_w, mode_h, rotation);
        let reference = output
            .size_mm
            .as_ref()
            .and_then(|size| super::reference_extent(size.width, size.height, rotation));
        let is_primary = output.priority == 1 && !primary_seen;
        primary_seen |= is_primary;
        displays.push(DisplayInfo {
            key: if output.name.is_empty() {
                format!("kde:{}", output.id)
            } else {
                output.name.clone()
            },
            name: if output.name.is_empty() {
                format!("Display {}", output.id)
            } else {
                output.name.clone()
            },
            bounds: Rect::new(pos.x, pos.y, logical.width, logical.height),
            pixel_width: pixel_w as u32,
            pixel_height: pixel_h as u32,
            reference_extent: reference,
            rotation_deg: rotation,
            is_primary,
            is_builtin: builtin_connector(&output.name),
            is_virtual: virtual_name(&output.name),
        });
    }
    if !primary_seen && let Some(first) = displays.first_mut() {
        first.is_primary = true;
    }
    displays.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then(a.bounds.x.total_cmp(&b.bounds.x))
            .then(a.bounds.y.total_cmp(&b.bounds.y))
    });
    Ok(displays)
}

/// Native layout baseline for origin-only writes. Keys match [`parse`];
/// `mode` is the current KScreen mode id used to fence stale applies, and
/// every member of a clone group is marked with a `mirror_of` partner so the
/// writer can refuse mirrored desktops before touching them.
pub(super) fn native(bytes: &[u8]) -> Result<NativeConfiguration, String> {
    let root: Root = serde_json::from_slice(bytes).map_err(|error| format!("kscreen JSON: {error}"))?;
    // The direction of `clones` is not part of KScreen's public JSON contract,
    // so mark both ends of every pair. A wrong direction can only make a
    // mirrored desktop look mirrored (which writers refuse), never cause a
    // partial write.
    let mut mirror: BTreeMap<String, String> = BTreeMap::new();
    for output in &root.outputs {
        for clone in &output.clones {
            if output.name.is_empty() || clone.is_empty() || clone == &output.name {
                continue;
            }
            mirror.entry(clone.clone()).or_insert_with(|| output.name.clone());
            mirror.entry(output.name.clone()).or_insert_with(|| clone.clone());
        }
    }
    let mut displays = Vec::new();
    let mut primary_seen = false;
    for output in &root.outputs {
        if !output.connected || !output.enabled {
            continue;
        }
        let Some(pos) = output.pos.as_ref() else { continue };
        let Some(logical) = output.size.as_ref() else { continue };
        if logical.width <= 0.0 || logical.height <= 0.0 {
            continue;
        }
        let is_primary = output.priority == 1 && !primary_seen;
        primary_seen |= is_primary;
        displays.push(NativeDisplay {
            key: if output.name.is_empty() {
                format!("kde:{}", output.id)
            } else {
                output.name.clone()
            },
            bounds: Rect::new(pos.x, pos.y, logical.width, logical.height),
            primary: is_primary,
            mirror_of: mirror.get(&output.name).cloned(),
            mode: output.current_mode_id.clone().unwrap_or_else(|| "0".into()),
        });
    }
    if !primary_seen && let Some(first) = displays.first_mut() {
        first.primary = true;
    }
    let mut configuration = NativeConfiguration { displays };
    configuration.canonicalize();
    Ok(configuration)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kscreen_geometry_and_rotation() {
        let json = br#"{
          "outputs": [{
            "id": 1, "name": "DP-1", "connected": true, "enabled": true,
            "priority": 1, "scale": 2, "rotation": 8,
            "pos": {"x": 1920, "y": 0},
            "size": {"width": 1280, "height": 720},
            "sizeMM": {"width": 600, "height": 340},
            "currentModeId": "7",
            "modes": [{"id": "7", "size": {"width": 1440, "height": 2560}}]
          }]
        }"#;
        let displays = parse(json).unwrap();
        assert_eq!(displays.len(), 1);
        let display = &displays[0];
        assert_eq!(display.bounds, Rect::new(1920.0, 0.0, 1280.0, 720.0));
        assert_eq!((display.pixel_width, display.pixel_height), (2560, 1440));
        assert_eq!(display.rotation_deg, 90);
        assert!(display.is_primary);
    }

    #[test]
    fn native_marks_primary_mode_and_clone_groups() {
        let json = br#"{
          "outputs": [
            {"id":1,"name":"DP-1","connected":true,"enabled":true,"priority":1,"rotation":1,
             "pos":{"x":0,"y":0},"size":{"width":2560,"height":1440},"currentModeId":"7",
             "clones":[],"modes":[{"id":"7","size":{"width":2560,"height":1440}}]},
            {"id":2,"name":"HDMI-A-1","connected":true,"enabled":true,"priority":2,"rotation":1,
             "pos":{"x":2560,"y":0},"size":{"width":1920,"height":1080},"currentModeId":"1",
             "clones":["DP-1"],"modes":[{"id":"1","size":{"width":1920,"height":1080}}]}
          ]
        }"#;
        let config = native(json).unwrap();
        assert_eq!(config.displays.len(), 2);
        let dp = config.displays.iter().find(|display| display.key == "DP-1").unwrap();
        assert!(dp.primary);
        assert_eq!(dp.mode, "7");
        assert_eq!(dp.mirror_of.as_deref(), Some("HDMI-A-1"));
        let hdmi = config
            .displays
            .iter()
            .find(|display| display.key == "HDMI-A-1")
            .unwrap();
        assert_eq!(hdmi.mirror_of.as_deref(), Some("DP-1"));
    }
}
