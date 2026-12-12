//! wlroots output enumeration from `wlr-randr --json`.
//!
//! This covers sway, niri and other compositors that implement
//! `zwlr_output_manager_v1` and ship the `wlr-randr` tool. The JSON shape is
//! read tolerantly because field presence varies between wlr-randr releases.

use oink_foundation::{display::DisplayInfo, geom::Rect};
use serde_json::Value;

use crate::arrangement::{NativeConfiguration, NativeDisplay};

use super::{builtin_connector, virtual_name};

fn number(value: &Value, key: &str) -> Option<f64> {
    value.get(key)?.as_f64()
}

fn transform_degrees(value: &Value) -> u16 {
    match value {
        Value::Number(number) => match number.as_u64() {
            Some(1) => 270,
            Some(2) => 180,
            Some(3) => 90,
            _ => 0,
        },
        Value::String(text) => match text.as_str() {
            "90" | "flipped-90" => 270,
            "180" | "flipped-180" => 180,
            "270" | "flipped-270" => 90,
            _ => 0,
        },
        _ => 0,
    }
}

fn mode_size(mode: &Value) -> Option<(f64, f64)> {
    Some((number(mode, "width")?, number(mode, "height")?))
}

fn current_mode(output: &Value) -> Option<&Value> {
    let modes = output.get("modes").and_then(Value::as_array);
    modes
        .and_then(|modes| {
            modes
                .iter()
                .find(|mode| mode.get("current").and_then(Value::as_bool) == Some(true))
        })
        .or_else(|| output.get("current_mode").filter(|mode| mode.is_object()))
        .or_else(|| {
            let index = output.get("current_mode")?.as_u64()? as usize;
            modes?.get(index)
        })
}

/// Logical screen size for the current mode, after scale and rotation.
fn logical_size(output: &Value, mode: &Value) -> Option<(f64, f64, u16)> {
    let (mode_w, mode_h) = mode_size(mode)?;
    let scale = number(output, "scale").filter(|scale| *scale > 0.0).unwrap_or(1.0);
    let rotation = output.get("transform").map(transform_degrees).unwrap_or(0);
    let (logical_w, logical_h) = if rotation == 90 || rotation == 270 {
        ((mode_h / scale).round().max(1.0), (mode_w / scale).round().max(1.0))
    } else {
        ((mode_w / scale).round().max(1.0), (mode_h / scale).round().max(1.0))
    };
    Some((logical_w, logical_h, rotation))
}

pub(super) fn parse(bytes: &[u8]) -> Result<Vec<DisplayInfo>, String> {
    let root: Value = serde_json::from_slice(bytes).map_err(|error| format!("wlr-randr JSON: {error}"))?;
    let outputs = root
        .as_array()
        .ok_or_else(|| "wlr-randr: expected an output array".to_string())?;
    let mut displays = Vec::new();
    for output in outputs {
        if output.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(name) = output.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(position) = output.get("position") else {
            continue;
        };
        let (Some(x), Some(y)) = (number(position, "x"), number(position, "y")) else {
            continue;
        };
        let Some(mode) = current_mode(output) else {
            continue;
        };
        let Some((mode_w, mode_h)) = mode_size(mode) else {
            continue;
        };
        let Some((logical_w, logical_h, rotation)) = logical_size(output, mode) else {
            continue;
        };
        let (pixel_w, pixel_h) = super::rotated(mode_w, mode_h, rotation);
        let physical = output.get("physical_size");
        let reference = physical
            .and_then(|size| super::reference_extent(number(size, "width")?, number(size, "height")?, rotation));
        let model = output.get("model").and_then(Value::as_str).unwrap_or("");
        let make = output.get("make").and_then(Value::as_str).unwrap_or("");
        let display_name = if model.is_empty() {
            name.to_string()
        } else {
            format!("{make} {model}").trim().to_string()
        };
        displays.push(DisplayInfo {
            key: name.to_string(),
            name: display_name,
            bounds: Rect::new(x, y, logical_w, logical_h),
            pixel_width: pixel_w as u32,
            pixel_height: pixel_h as u32,
            reference_extent: reference,
            rotation_deg: rotation,
            is_primary: output.get("primary").and_then(Value::as_bool).unwrap_or(false),
            is_builtin: builtin_connector(name),
            is_virtual: virtual_name(name),
        });
    }
    if displays.is_empty() {
        return Err("wlr-randr: no enabled outputs".into());
    }
    if !displays.iter().any(|display| display.is_primary)
        && let Some(first) = displays.first_mut()
    {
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

/// Native layout baseline for the origin-only writer. Positions are already in
/// layout coordinates; the mode fingerprint (resolution and refresh) does not
/// include the position, so a move is not mistaken for a mode change.
pub(super) fn native(bytes: &[u8]) -> Result<NativeConfiguration, String> {
    let root: Value = serde_json::from_slice(bytes).map_err(|error| format!("wlr-randr JSON: {error}"))?;
    let outputs = root
        .as_array()
        .ok_or_else(|| "wlr-randr: expected an output array".to_string())?;
    let mut displays = Vec::new();
    for output in outputs {
        if output.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(name) = output.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(position) = output.get("position") else {
            continue;
        };
        let (Some(x), Some(y)) = (number(position, "x"), number(position, "y")) else {
            continue;
        };
        let Some(mode) = current_mode(output) else {
            continue;
        };
        let Some((mode_w, mode_h)) = mode_size(mode) else {
            continue;
        };
        let Some((logical_w, logical_h, _)) = logical_size(output, mode) else {
            continue;
        };
        let refresh = number(mode, "refresh").unwrap_or(0.0);
        displays.push(NativeDisplay {
            key: name.to_string(),
            bounds: Rect::new(x, y, logical_w, logical_h),
            primary: false,
            mirror_of: None,
            mode: format!("{mode_w}x{mode_h}@{refresh}"),
        });
    }
    if displays.is_empty() {
        return Err("wlr-randr: no enabled outputs".into());
    }
    // wlroots has no primary-output concept. Prefer the output at the layout
    // origin: arrangement keeps the primary at (0,0), so choosing anything
    // else would make every origin edit invalid.
    if let Some(origin) = displays
        .iter_mut()
        .find(|display| display.bounds.x == 0.0 && display.bounds.y == 0.0)
    {
        origin.primary = true;
    } else if let Some(first) = displays.first_mut() {
        first.primary = true;
    }
    let mut configuration = NativeConfiguration { displays };
    configuration.canonicalize();
    Ok(configuration)
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSON: &[u8] = br#"[
      {"name":"HEADLESS-2","enabled":true,"position":{"x":1920,"y":0},"scale":2.0,"transform":"90",
       "modes":[{"width":2560,"height":1440,"refresh":59940.0,"current":true}]},
      {"name":"HEADLESS-1","enabled":true,"position":{"x":0,"y":0},"scale":1.0,"transform":"normal",
       "modes":[{"width":1920,"height":1080,"refresh":60000.0,"current":true}]},
      {"name":"HEADLESS-3","enabled":false,"position":{"x":0,"y":0},"scale":1.0,
       "modes":[{"width":1280,"height":720,"current":true}]}
    ]"#;

    #[test]
    fn native_reads_positions_scaled_bounds_and_modes() {
        let configuration = native(JSON).expect("native");
        assert_eq!(configuration.displays.len(), 2);
        let first = configuration
            .displays
            .iter()
            .find(|display| display.key == "HEADLESS-1")
            .unwrap();
        assert!(first.primary);
        assert_eq!(first.bounds, Rect::new(0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(first.mode, "1920x1080@60000");
        let second = configuration
            .displays
            .iter()
            .find(|display| display.key == "HEADLESS-2")
            .unwrap();
        assert!(!second.primary);
        assert_eq!(second.bounds, Rect::new(1920.0, 0.0, 720.0, 1280.0));
        assert_eq!(second.mode, "2560x1440@59940");
    }

    #[test]
    fn native_mode_fingerprint_ignores_position() {
        let moved = String::from_utf8(JSON.to_vec())
            .unwrap()
            .replace("\"x\":1920", "\"x\":3840");
        let before = native(JSON).expect("native");
        let after = native(moved.as_bytes()).expect("native");
        let mode = |configuration: &NativeConfiguration| {
            configuration
                .displays
                .iter()
                .find(|display| display.key == "HEADLESS-2")
                .unwrap()
                .mode
                .clone()
        };
        assert_eq!(mode(&before), mode(&after));
    }
}
