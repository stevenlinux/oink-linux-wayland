//! Manual Wayland clipboard probe.
//!
//! With no argument it prints the current selection, writes a test string, and
//! reads it back. With a file path it publishes that file as a `text/uri-list`
//! selection (the same shape a file manager copy produces) and keeps the
//! selection alive long enough for Oink to capture it.
//!
//! ```text
//! cargo run -p oink-clipboard --example linux_clipboard_probe
//! cargo run -p oink-clipboard --example linux_clipboard_probe -- /tmp/a.png
//! ```

#[cfg(not(any(target_os = "macos", windows)))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Duration;

    let backend = oink_clipboard::platform_backend()?;
    // The watcher observes the current selection asynchronously; give it a
    // bounded window so the initial read reflects an existing clipboard.
    let deadline = std::time::Instant::now() + Duration::from_millis(1200);
    while backend.change_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("initial count={}", backend.change_count());
    let before = backend.read()?;
    println!("initial items={:?} sensitivity={:?}", before.items, before.sensitivity);

    if std::env::args().nth(1).as_deref() == Some("--read") {
        for item in &before.items {
            match item {
                oink_foundation::clipboard::ClipData::Png(bytes) => println!("png {} bytes", bytes.len()),
                oink_foundation::clipboard::ClipData::Files(entries) => println!(
                    "files {:?}",
                    entries
                        .iter()
                        .map(|entry| (entry.path.clone(), entry.local_path.clone()))
                        .collect::<Vec<_>>()
                ),
                other => println!("item {:?}", std::mem::discriminant(other)),
            }
        }
        return Ok(());
    }

    if let Some(path) = std::env::args_os().nth(1) {
        let path = std::path::PathBuf::from(path);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let entry = oink_foundation::clipboard::FileEntry {
            path: name,
            is_dir: path.is_dir(),
            size: std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0),
            modified_ms: None,
            local_path: Some(path),
        };
        let mut items = vec![oink_foundation::clipboard::ClipData::Files(vec![entry])];
        if std::env::args_os().nth(2).is_some() {
            // A file manager may also expose an image thumbnail flavor. Add a
            // deliberately different 1x1 PNG to observe which representation
            // wins on the receiving side.
            items.insert(
                0,
                oink_foundation::clipboard::ClipData::Png(vec![
                    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
                    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
                    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
                    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
                    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
                ]),
            );
        }
        let count = backend.write(&items, oink_foundation::clipboard::Sensitivity::Normal)?;
        println!("wrote file count={count}");
        // The selection is served by this process; keep it alive while the
        // backend watcher and its peers observe the copy.
        std::thread::sleep(Duration::from_secs(60));
        return Ok(());
    }

    let count = backend.write(
        &[oink_foundation::clipboard::ClipData::Text(
            "hello from oink linux".into(),
        )],
        oink_foundation::clipboard::Sensitivity::Normal,
    )?;
    println!("wrote count={count}");
    std::thread::sleep(Duration::from_millis(300));
    let after = backend.read()?;
    println!(
        "after count={} backend={} items={:?}",
        after.change_count,
        backend.change_count(),
        after.items
    );
    Ok(())
}

#[cfg(any(target_os = "macos", windows))]
fn main() {
    eprintln!("linux_clipboard_probe only runs on Linux");
}
