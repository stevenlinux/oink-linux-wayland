//! Linux 音频冒烟（手动，不进自动测试）：
//!
//! ```text
//! cargo run -p oink-audio --example linux_smoke
//! ```
//!
//! 枚举 cpal 输出、打开默认输出 3 秒（输出静音），期间有错误就打印。
//! 用于确认容器/宿主上的 ALSA→PipeWire 通路是否可用。

fn main() {
    let outputs = oink_audio::playback::outputs().expect("enumerate outputs");
    for output in &outputs {
        println!(
            "{} {} — {}",
            if output.is_default { "*" } else { " " },
            output.id,
            output.name
        );
    }
    let Some(output) = outputs
        .iter()
        .find(|output| output.is_default)
        .or_else(|| outputs.first())
    else {
        eprintln!("no audio output device");
        std::process::exit(1);
    };
    let sink = oink_audio::sink::Sink::start(&output.id).expect("open cpal output");
    println!("playback open: {:?}", sink.info());
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Some(error) = sink.error() {
            eprintln!("playback error: {error}");
            std::process::exit(1);
        }
    }
    println!("playback stayed open for 3 s");
}
