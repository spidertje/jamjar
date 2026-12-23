// Headless CLAP host: loads libjamjar_clap.so, feeds it a 880 Hz sine
// at ~realtime pace for ~6 s, and checks the plugin's OUTPUT contains
// both the hub click and the other players' tones (fed by jamjar-sim).
// Pass/fail via exit code; pairs with tools/verify_session.py for stems.
use clack_host::prelude::*;
use std::time::{Duration, Instant};

struct MyHostShared;
impl<'a> SharedHandler<'a> for MyHostShared {
    fn request_restart(&self) {}
    fn request_process(&self) {}
    fn request_callback(&self) {}
}

struct MyHost;
impl HostHandlers for MyHost {
    type Shared<'a> = MyHostShared;
    type MainThread<'a> = ();
    type AudioProcessor<'a> = ();
}

fn goertzel(x: &[f32], freq: f64, sr: f64) -> f64 {
    let n = x.len() as f64;
    let w = 2.0 * std::f64::consts::PI * freq / sr;
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &v in x {
        let s0 = v as f64 + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / n
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).unwrap_or("target/debug/libjamjar_clap.so".into());
    let host_info = HostInfo::new("jamjar-clapcheck", "jamjar", "https://github.com/spidertje/jamjar", "0.1")?;

    // SAFETY: we load our own freshly-built plugin library.
    let entry = unsafe { PluginEntry::load(&path) }?;
    let factory = entry.get_plugin_factory().ok_or("no plugin factory")?;
    let desc = factory
        .plugin_descriptors()
        .find(|d| d.id().map(|id| id.to_bytes() == b"com.jamjar.jamjar").unwrap_or(false))
        .ok_or("com.jamjar.jamjar not found in entry")?;
    println!("[clapcheck] found plugin: {:?}", desc.name().map(|n| n.to_string_lossy().to_string()));

    let mut instance = PluginInstance::<MyHost>::new(
        |_| MyHostShared,
        |_| (),
        &entry,
        desc.id().unwrap(),
        &host_info,
    )?;

    const SR: f64 = 48000.0;
    const BLOCK: usize = 512;
    let audio_configuration = PluginAudioConfiguration {
        sample_rate: SR,
        min_frames_count: BLOCK as u32,
        max_frames_count: BLOCK as u32,
    };
    let stopped = instance.activate(|_, _| (), audio_configuration)?;

    // ~6.4 s of paced processing
    let blocks = 600usize;

    let mut captured: Vec<f32> = Vec::with_capacity(SR as usize * 7);
    let started = Instant::now();

    let mut input_audio_buffers = [[0.0f32; BLOCK]; 2];
    let mut output_audio_buffers = [[0.0f32; BLOCK]; 2];
    let mut input_ports = AudioPorts::with_capacity(2, 1);
    let mut output_ports = AudioPorts::with_capacity(2, 1);
    let input_events_buffer = EventBuffer::new();
    let mut output_events_buffer = EventBuffer::new();

    let mut phase = 0.0f64;
    let mut audio = stopped.start_processing()?;

    for b in 0..blocks {
        // generate 440 Hz at realtime pace
        for i in 0..BLOCK {
            let s = (2.0 * std::f64::consts::PI * 880.0 * phase / SR).sin() as f32 * 0.5;
            phase += 1.0;
            if phase >= SR {
                phase -= SR;
            }
            input_audio_buffers[0][i] = s;
            input_audio_buffers[1][i] = s;
        }
        for ch in &mut output_audio_buffers {
            ch.fill(0.0);
        }

        let input_events = InputEvents::from_buffer(&input_events_buffer);
        let mut output_events = OutputEvents::from_buffer(&mut output_events_buffer);

        let input_audio = input_ports.with_input_buffers([AudioPortBuffer {
            latency: 0,
            channels: AudioPortBufferType::f32_input_only(
                input_audio_buffers.iter_mut().map(|b| InputChannel::constant(b)),
            ),
        }]);
        let mut output_audio = output_ports.with_output_buffers([AudioPortBuffer {
            latency: 0,
            channels: AudioPortBufferType::f32_output_only(
                output_audio_buffers.iter_mut().map(|b| b.as_mut_slice()),
            ),
        }]);

        let _status = audio.process(
            &input_audio,
            &mut output_audio,
            &input_events,
            &mut output_events,
            None,
            None,
        )?;

        captured.extend_from_slice(&output_audio_buffers[0]);

        // pace like a realtime host
        let want = Duration::from_secs_f64((b + 1) as f64 * BLOCK as f64 / SR);
        if let Some(rem) = want.checked_sub(started.elapsed()) {
            std::thread::sleep(rem);
        }
    }
    let audio = audio.stop_processing();
    instance.deactivate(audio);

    // ---- analysis: only look after the first ~1.5 s (join+sync+anchor) ----
    let skip = (SR as usize) * 15 / 10;
    let tail = &captured[skip..];
    let click = goertzel(tail, 1000.0, SR) + goertzel(tail, 1500.0, SR);
    let others = goertzel(tail, 330.0, SR) + goertzel(tail, 220.0, SR);
    let self_leak = goertzel(tail, 880.0, SR);
    println!(
        "[clapcheck] click={click:.5} others={others:.5} self880={self_leak:.5} (norm per-sample)"
    );

    let mut fail = 0;
    if click < 1e-4 {
        println!("[clapcheck] FAIL: no hub click in plugin output");
        fail = 1;
    }
    if others < 1e-4 {
        println!("[clapcheck] FAIL: no other players' audio in plugin output");
        fail = 1;
    }
    if self_leak > 1e-3 {
        println!("[clapcheck] WARN: input appearing in output (loopback risk)");
    }
    if fail == 0 {
        println!("[clapcheck] PASS");
    }
    std::process::exit(fail);
}
