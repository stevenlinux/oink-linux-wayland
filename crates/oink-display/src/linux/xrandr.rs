//! X11 output enumeration from `xrandr --query`.
//!
//! Every Xorg session in practice ships `xrandr`, including desktops without
//! KScreen/COSMIC tooling. The text format is stable; one line per output:
//!
//! ```text
//! HDMI-1 connected primary 1920x1080+0+0 normal (normal left ...) 527mm x 296mm
//! DP-2 connected 1080x1920+1920+0 left (normal left ...) 345mm x 194mm
//! ```
//!
//! Enumeration stays read-only: Oink writes layouts only through KScreen.

use oink_foundation::{display::DisplayInfo, geom::Rect};

use super::{builtin_connector, reference_extent, virtual_name};

pub fn parse(bytes: &[u8]) -> Result<Vec<DisplayInfo>, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| format!("xrandr output is not UTF-8: {error}"))?;
    let mut displays = Vec::new();
    for line in text.lines() {
        if !line.starts_with(|character: char| character.is_ascii_alphabetic()) {
            // Indented mode lists never start a new output.
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 || parts[0] == "Screen" {
            continue;
        }
        let connected = match parts[1] {
            "connected" => true,
            "disconnected" => false,
            _ => continue,
        };
        if !connected {
            continue;
        }
        let mut index = 2;
        let mut primary = false;
        if parts.get(index) == Some(&"primary") {
            primary = true;
            index += 1;
        }
        let Some(geometry) = parts.get(index).and_then(|token| parse_geometry(token)) else {
            continue;
        };
        index += 1;
        let rotation = match parts.get(index).copied() {
            Some("left") => 270,
            Some("inverted") => 180,
            Some("right") => 90,
            _ => 0,
        };
        let millimetres: Vec<f64> = parts
            .iter()
            .filter_map(|token| token.strip_suffix("mm"))
            .filter_map(|value| value.parse::<f64>().ok())
            .collect();
        let extent = match millimetres.as_slice() {
            [width, height, ..] => reference_extent(*width, *height, rotation),
            _ => None,
        };
        let (width, height, x, y) = geometry;
        displays.push(DisplayInfo {
            key: parts[0].to_string(),
            name: parts[0].to_string(),
            bounds: Rect::new(x, y, width, height),
            pixel_width: width as u32,
            pixel_height: height as u32,
            reference_extent: extent,
            rotation_deg: rotation,
            is_primary: primary,
            is_builtin: builtin_connector(parts[0]),
            is_virtual: virtual_name(parts[0]),
        });
    }
    Ok(displays)
}

/// Parses `1920x1080+0+0` (and the rare negative-offset form) into
/// `(width, height, x, y)`.
fn parse_geometry(token: &str) -> Option<(f64, f64, f64, f64)> {
    let (size, rest) = token.split_once('+').or_else(|| token.split_once('-'))?;
    let (width, height) = size.split_once('x')?;
    let width: f64 = width.parse().ok()?;
    let height: f64 = height.parse().ok()?;
    let (x, y) = rest.split_once('+').or_else(|| rest.split_once('-'))?;
    Some((width, height, x.parse().ok()?, y.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_connected_outputs_only() {
        let text = b"Screen 0: minimum 8 x 8, current 3840 x 1080, maximum 32767 x 32767\n\
DP-1 connected primary 1920x1080+0+0 normal (normal left inverted right x axis y axis) 527mm x 296mm\n\
   1920x1080     60.00*+\n\
HDMI-1 connected 1920x1080+1920+0 left (normal left inverted right x axis y axis) 527mm x 296mm\n\
DP-2 disconnected (normal left inverted right x axis y axis)\n";
        let displays = parse(text).expect("parse");
        assert_eq!(displays.len(), 2);
        assert_eq!(displays[0].key, "DP-1");
        assert!(displays[0].is_primary);
        assert_eq!(displays[0].bounds, Rect::new(0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(displays[1].rotation_deg, 270);
        assert_eq!(displays[1].bounds.x, 1920.0);
        assert!(displays[0].reference_extent.is_some());
    }

    #[test]
    fn rejects_malformed_geometry() {
        assert_eq!(parse_geometry("1920x1080"), None);
        assert_eq!(parse_geometry("1920x+0+0"), None);
        assert_eq!(parse_geometry("1920x1080+0+0"), Some((1920.0, 1080.0, 0.0, 0.0)));
    }
}
