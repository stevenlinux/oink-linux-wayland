//! wlroots output enumeration from `wlr-randr --json`.
//!
//! This covers sway, niri and other compositors that implement
//! `zwlr_output_manager_v1` and ship the `wlr-randr` tool. The JSON shape is
//! read tolerantly because field presence varies between wlr-randr releases.

use oink_foundation::{display::DisplayInfo, geom::Rect};
use serde_json::Value;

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
        let modes = output.get("modes").and_then(Value::as_array);
        let current = modes
            .and_then(|modes| {
                modes
                    .iter()
                    .find(|mode| mode.get("current").and_then(Value::as_bool) == Some(true))
            })
            .or_else(|| output.get("current_mode").filter(|mode| mode.is_object()))
            .or_else(|| {
                let index = output.get("current_mode")?.as_u64()? as usize;
                modes?.get(index)
            });
        let Some((mode_w, mode_h)) = current.and_then(mode_size) else {
            continue;
        };
        let scale = number(output, "scale").filter(|scale| *scale > 0.0).unwrap_or(1.0);
        let rotation = output.get("transform").map(transform_degrees).unwrap_or(0);
        let (pixel_w, pixel_h) = super::rotated(mode_w, mode_h, rotation);
        let (logical_w, logical_h) = if rotation == 90 || rotation == 270 {
            ((mode_h / scale).round().max(1.0), (mode_w / scale).round().max(1.0))
        } else {
            ((mode_w / scale).round().max(1.0), (mode_h / scale).round().max(1.0))
        };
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
