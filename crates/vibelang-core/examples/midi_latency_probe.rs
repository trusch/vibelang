//! Print the JACK playback latency of a client's output ports, as used by
//! the MIDI latency compensation (`vibe run --midi-latency auto`).
//!
//! `cargo run -p vibelang-core --features jack-latency --example midi_latency_probe -- VibelangWF`

fn main() {
    let client = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "SuperCollider".to_string());
    match vibelang_core::midi_latency::measure_jack_playback_latency(&client) {
        None => println!("libjack or JACK/PipeWire server unavailable -> compensation 0 ms"),
        Some(sample) => {
            println!("sample rate: {} Hz", sample.sample_rate);
            for (name, min, max) in &sample.ports {
                println!("{name}: playback latency [{min} {max}] frames");
            }
            match (sample.frames, sample.latency()) {
                (Some(frames), Some(latency)) => println!(
                    "compensation: {frames} frames = {:.3} ms",
                    latency.as_secs_f64() * 1000.0
                ),
                _ => println!("no connected output port of '{client}' -> compensation 0 ms"),
            }
        }
    }
}
