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
//! Enumeration is read-only. Layout writes go through [`super`]'s X11 writer
//! with `xrandr --output ... --pos`; this module only parses the baseline.

use oink_foundation::{display::DisplayInfo, geom::Rect};

use crate::arrangement::{NativeConfiguration, NativeDisplay};

use super::{builtin_connector, reference_extent, virtual_name};

struct Output {
    key: String,
    primary: bool,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    rotation: u16,
    extent: Option<oink_foundation::geom::Size>,
}

/// Parses one xrandr output line into its position-independent fields. Output
/// lines start at column zero; mode lists are indented and the `Screen`/`Monitors`
/// headers are skipped.
fn outputs(bytes: &[u8]) -> Result<Vec<Output>, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| format!("xrandr output is not UTF-8: {error}"))?;
    let mut outputs = Vec::new();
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
        outputs.push(Output {
            key: parts[0].to_string(),
            primary,
            x,
            y,
            width,
            height,
            rotation,
            extent,
        });
    }
    Ok(outputs)
}

pub fn parse(bytes: &[u8]) -> Result<Vec<DisplayInfo>, String> {
    Ok(outputs(bytes)?
        .into_iter()
        .map(|output| DisplayInfo {
            name: output.key.clone(),
            is_primary: output.primary,
            is_builtin: builtin_connector(&output.key),
            is_virtual: virtual_name(&output.key),
            pixel_width: output.width as u32,
            pixel_height: output.height as u32,
            bounds: Rect::new(output.x, output.y, output.width, output.height),
            reference_extent: output.extent,
            rotation_deg: output.rotation,
            key: output.key,
        })
        .collect())
}

/// Native layout baseline for the origin-only writer.
///
/// The mode fingerprint deliberately excludes the position so a move does not
/// look like a mode change. xrandr does not expose clone flags, so outputs that
/// report the same rectangle are treated as one mirror group; the first output
/// in server order is the source and the rest follow it. Writers refuse a
/// configuration containing followers, matching the KDE backend.
pub(super) fn native(bytes: &[u8]) -> Result<NativeConfiguration, String> {
    let mut displays: Vec<NativeDisplay> = outputs(bytes)?
        .into_iter()
        .map(|output| NativeDisplay {
            key: output.key,
            bounds: Rect::new(output.x, output.y, output.width, output.height),
            primary: output.primary,
            mirror_of: None,
            mode: format!("{}x{}@{}", output.width, output.height, output.rotation),
        })
        .collect();
    if displays.is_empty() {
        return Err("xrandr: no connected outputs".into());
    }
    for index in 0..displays.len() {
        if displays[index].mirror_of.is_some() {
            continue;
        }
        let source = displays[index].key.clone();
        let bounds = displays[index].bounds;
        for follower in displays.iter_mut().skip(index + 1) {
            if follower.mirror_of.is_none() && follower.bounds == bounds {
                follower.mirror_of = Some(source.clone());
            }
        }
    }
    // Exactly one primary source: follow a primary clone flag back to its
    // group source, and otherwise promote the first source.
    let primary = displays
        .iter()
        .position(|display| display.primary)
        .map(|index| {
            displays[index]
                .mirror_of
                .clone()
                .unwrap_or_else(|| displays[index].key.clone())
        })
        .or_else(|| {
            displays
                .iter()
                .find(|display| display.mirror_of.is_none() && display.bounds.x == 0.0 && display.bounds.y == 0.0)
                .or_else(|| displays.iter().find(|display| display.mirror_of.is_none()))
                .map(|display| display.key.clone())
        });
    for display in &mut displays {
        display.primary = false;
    }
    if let Some(key) = primary
        && let Some(display) = displays.iter_mut().find(|display| display.key == key)
    {
        display.primary = true;
    }
    let mut configuration = NativeConfiguration { displays };
    configuration.canonicalize();
    Ok(configuration)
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

    #[test]
    fn native_keeps_positions_out_of_the_mode_fingerprint() {
        let text = b"DP-1 connected primary 1920x1080+0+0 normal (normal) 527mm x 296mm\n\
HDMI-1 connected 2560x1440+1920+0 normal (normal) 600mm x 340mm\n";
        let configuration = native(text).expect("native");
        assert_eq!(configuration.displays.len(), 2);
        let dp = configuration
            .displays
            .iter()
            .find(|display| display.key == "DP-1")
            .unwrap();
        assert!(dp.primary);
        assert_eq!(dp.mode, "1920x1080@0");
        assert_eq!(dp.mirror_of, None);
        let moved = b"DP-1 connected primary 1920x1080+0+0 normal (normal) 527mm x 296mm\n\
HDMI-1 connected 2560x1440+3840+0 normal (normal) 600mm x 340mm\n";
        let shifted = native(moved).expect("native");
        let mode = |configuration: &NativeConfiguration| {
            configuration
                .displays
                .iter()
                .find(|display| display.key == "HDMI-1")
                .unwrap()
                .mode
                .clone()
        };
        assert_eq!(mode(&configuration), mode(&shifted));
    }

    #[test]
    fn native_marks_identical_rectangles_as_a_mirror_group() {
        let text = b"DP-1 connected primary 1920x1080+0+0 normal (normal) 527mm x 296mm\n\
HDMI-1 connected 1920x1080+0+0 normal (normal) 527mm x 296mm\n";
        let configuration = native(text).expect("native");
        let dp = configuration
            .displays
            .iter()
            .find(|display| display.key == "DP-1")
            .unwrap();
        let hdmi = configuration
            .displays
            .iter()
            .find(|display| display.key == "HDMI-1")
            .unwrap();
        assert!(dp.primary);
        assert_eq!(dp.mirror_of, None);
        assert_eq!(hdmi.mirror_of.as_deref(), Some("DP-1"));
        assert!(!hdmi.primary);
    }

    #[test]
    fn native_moves_a_primary_flag_off_a_mirror_follower() {
        let text = b"DP-1 connected 1920x1080+0+0 normal (normal) 527mm x 296mm\n\
HDMI-1 connected primary 1920x1080+0+0 normal (normal) 527mm x 296mm\n";
        let configuration = native(text).expect("native");
        let dp = configuration
            .displays
            .iter()
            .find(|display| display.key == "DP-1")
            .unwrap();
        let hdmi = configuration
            .displays
            .iter()
            .find(|display| display.key == "HDMI-1")
            .unwrap();
        assert_eq!(hdmi.mirror_of.as_deref(), Some("DP-1"));
        assert!(dp.primary);
        assert!(!hdmi.primary);
    }
}
