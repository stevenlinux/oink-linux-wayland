//! COSMIC output enumeration from `cosmic-randr list --kdl`.
//!
//! The KDL document is line-oriented and stable:
//!
//! ```text
//! output "HDMI-A-3" enabled=#true {
//!   description make="Samsung" model="F27G3xTF"
//!   physical 600 330
//!   position 0 0
//!   scale 1.00
//!   transform "normal"
//!   xwayland_primary #true
//!   modes { mode 1920 1080 60000 current=#true preferred=#true }
//! }
//! ```
//!
//! Geometry is logical; mode values are physical pixels. Wayland transforms
//! name the counter-clockwise rotation, so `"90"` becomes 270° clockwise.

use oink_foundation::{display::DisplayInfo, geom::Rect};

use super::{builtin_connector, virtual_name};

#[derive(Default)]
struct Output {
    connector: String,
    enabled: bool,
    make: String,
    model: String,
    physical: Option<(f64, f64)>,
    position: Option<(f64, f64)>,
    scale: f64,
    transform: String,
    primary: bool,
    current_mode: Option<(f64, f64)>,
}

fn first_quoted(text: &str) -> Option<String> {
    let rest = &text[text.find('"')? + 1..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn value_after<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let start = line.find(key)? + key.len();
    line.get(start..).map(str::trim)
}

fn numbers(line: &str) -> Vec<f64> {
    line.split_whitespace()
        .filter_map(|token| token.parse::<f64>().ok())
        .collect()
}

/// Wayland transform name → clockwise degrees.
fn clockwise(transform: &str) -> u16 {
    match transform {
        "90" | "flipped-90" => 270,
        "180" | "flipped-180" => 180,
        "270" | "flipped-270" => 90,
        _ => 0,
    }
}

impl Output {
    fn parse_line(&mut self, line: &str) {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("description ") {
            if let Some(make) = value_after(rest, "make=").and_then(first_quoted) {
                self.make = make;
            }
            if let Some(model) = value_after(rest, "model=").and_then(first_quoted) {
                self.model = model;
            }
        } else if let Some(rest) = line.strip_prefix("physical ") {
            let n = numbers(rest);
            if n.len() >= 2 {
                self.physical = Some((n[0], n[1]));
            }
        } else if let Some(rest) = line.strip_prefix("position ") {
            let n = numbers(rest);
            if n.len() >= 2 {
                self.position = Some((n[0], n[1]));
            }
        } else if let Some(rest) = line.strip_prefix("scale ") {
            if let Some(value) = numbers(rest).first() {
                self.scale = *value;
            }
        } else if let Some(rest) = line.strip_prefix("transform ") {
            if let Some(value) = first_quoted(rest) {
                self.transform = value;
            }
        } else if let Some(rest) = line.strip_prefix("xwayland_primary ") {
            self.primary = rest.trim() == "#true";
        } else if let Some(rest) = line.strip_prefix("mode ")
            && rest.contains("current=#true")
        {
            let n = numbers(rest);
            if n.len() >= 2 {
                self.current_mode = Some((n[0], n[1]));
            }
        }
    }

    fn finish(self) -> Option<DisplayInfo> {
        if !self.enabled {
            return None;
        }
        let (x, y) = self.position?;
        let (mode_w, mode_h) = self.current_mode?;
        let scale = if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        };
        let rotation = clockwise(&self.transform);
        let (pixel_w, pixel_h) = super::rotated(mode_w, mode_h, rotation);
        // `mode_w`/`mode_h` describe the pre-rotation framebuffer. The logical
        // size follows the output orientation, matching pixel_width/height.
        let (logical_w, logical_h) = if rotation == 90 || rotation == 270 {
            ((mode_h / scale).round().max(1.0), (mode_w / scale).round().max(1.0))
        } else {
            ((mode_w / scale).round().max(1.0), (mode_h / scale).round().max(1.0))
        };
        let reference = self.physical.and_then(|(w, h)| super::reference_extent(w, h, rotation));
        let is_builtin = builtin_connector(&self.connector);
        let is_virtual = virtual_name(&self.connector);
        let model = self.model.trim();
        let name = if model.is_empty() {
            self.connector.clone()
        } else {
            format!("{} {}", self.make.trim(), model).trim().to_string()
        };
        Some(DisplayInfo {
            key: self.connector,
            name,
            bounds: Rect::new(x, y, logical_w, logical_h),
            pixel_width: pixel_w as u32,
            pixel_height: pixel_h as u32,
            reference_extent: reference,
            rotation_deg: rotation,
            is_primary: self.primary,
            is_builtin,
            is_virtual,
        })
    }
}

pub(super) fn parse(bytes: &[u8]) -> Result<Vec<DisplayInfo>, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| format!("cosmic-randr UTF-8: {error}"))?;
    let mut displays = Vec::new();
    let mut current: Option<Output> = None;
    let mut depth = 0i32;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("output ") {
            if let Some(finished) = current.take().and_then(Output::finish) {
                displays.push(finished);
            }
            current = Some(Output {
                connector: first_quoted(rest).unwrap_or_default(),
                enabled: rest.contains("enabled=#true"),
                ..Output::default()
            });
            depth = 1;
        } else if let Some(output) = current.as_mut() {
            if trimmed.ends_with('{') {
                depth += 1;
            } else if trimmed == "}" {
                depth -= 1;
                if depth <= 0
                    && let Some(finished) = current.take().and_then(Output::finish)
                {
                    displays.push(finished);
                }
            } else {
                output.parse_line(trimmed);
            }
        }
    }
    if let Some(finished) = current.take().and_then(Output::finish) {
        displays.push(finished);
    }
    if displays.is_empty() {
        return Err("cosmic-randr: no enabled outputs".into());
    }
    let mut primary_seen = displays.iter().any(|display| display.is_primary);
    if !primary_seen && let Some(first) = displays.first_mut() {
        first.is_primary = true;
        primary_seen = true;
    }
    let _ = primary_seen;
    displays.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then(a.bounds.x.total_cmp(&b.bounds.x))
            .then(a.bounds.y.total_cmp(&b.bounds.y))
    });
    Ok(displays)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kdl_outputs() {
        let text = br#"output "HDMI-A-3" enabled=#true {
  description make="Samsung Electric Company" model="F27G3xTF"
  physical 600 330
  position 0 0
  scale 1.00
  transform "normal"
  xwayland_primary #true
  modes {
    mode 1920 1080 60000 current=#true preferred=#true
  }
}
output "eDP-1" enabled=#true {
  description make="BOE" model="Panel"
  physical 300 190
  position 1920 0
  scale 2.00
  transform "90"
  modes {
    mode 2560 1600 60000 current=#true
  }
}
"#;
        let displays = parse(text).unwrap();
        assert_eq!(displays.len(), 2);
        assert!(displays[0].is_primary);
        let panel = displays.iter().find(|d| d.key == "eDP-1").unwrap();
        assert_eq!(panel.bounds, Rect::new(1920.0, 0.0, 800.0, 1280.0));
        assert_eq!((panel.pixel_width, panel.pixel_height), (1600, 2560));
        assert_eq!(panel.rotation_deg, 270);
    }
}
