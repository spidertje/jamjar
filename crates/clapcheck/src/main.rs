// Headless CLAP host: loads libjamjar_clap.so, feeds it a 880 Hz sine
// at ~realtime pace for ~6 s, and checks the plugin's OUTPUT contains
// both the hub click and the other players' tones (fed by jamjar-sim).
// Pass/fail via exit code; pairs with tools/verify_session.py for stems.
use clack_extensions::params::{ParamInfoBuffer, PluginParams};
use clack_host::events::{
    event_types::{ParamValueEvent, TransportEvent, TransportFlags},
    EventFlags,
};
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
    let path = std::env::args()
        .nth(1)
        .unwrap_or("target/debug/libjamjar_clap.so".into());
    let host_info = HostInfo::new(
        "jamjar-clapcheck",
        "jamjar",
        "https://github.com/spidertje/jamjar",
        "0.1",
    )?;

    // SAFETY: we load our own freshly-built plugin library.
    let entry = unsafe { PluginEntry::load(&path) }?;
    let factory = entry.get_plugin_factory().ok_or("no plugin factory")?;
    let desc = factory
        .plugin_descriptors()
        .find(|d| {
            d.id()
                .map(|id| id.to_bytes() == b"com.jamjar.jamjar")
                .unwrap_or(false)
        })
        .ok_or("com.jamjar.jamjar not found in entry")?;
    println!(
        "[clapcheck] found plugin: {:?}",
        desc.name().map(|n| n.to_string_lossy().to_string())
    );

    let mut instance = PluginInstance::<MyHost>::new(
        |_| MyHostShared,
        |_| (),
        &entry,
        desc.id().unwrap(),
        &host_info,
    )?;

    // JJ_SR simulates a host running at any sample rate (e.g. 44100 for
    // GarageBand/Logic); the plugin must bridge to the 48 kHz hub grid.
    #[allow(non_snake_case)] // used like the former const throughout
    let SR: f64 = std::env::var("JJ_SR")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(48000.0);
    println!("[clapcheck] host sample rate {SR}");
    const BLOCK: usize = 512;
    let audio_configuration = PluginAudioConfiguration {
        sample_rate: SR,
        min_frames_count: BLOCK as u32,
        max_frames_count: BLOCK as u32,
    };
    let stopped = instance.activate(|_, _| (), audio_configuration)?;

    // ---- params extension: discover + read ----
    let ph = instance.plugin_handle();
    let params = ph
        .get_extension::<PluginParams>()
        .ok_or("params extension not exposed")?;
    let pcount = params.count(&ph);
    println!("[clapcheck] params: count={pcount}");
    if pcount != 2 {
        println!("[clapcheck] FAIL: expected 2 params");
        std::process::exit(1);
    }
    for i in 0..pcount {
        let mut buf = ParamInfoBuffer::new();
        if let Some(pi) = params.get_info(&ph, i, &mut buf) {
            println!(
                "[clapcheck] param {}: id={} name={:?} range=[{},{}] default={}",
                i,
                pi.id.get(),
                String::from_utf8_lossy(pi.name),
                pi.min_value,
                pi.max_value,
                pi.default_value
            );
        }
    }
    let others_id = ClapId::new(2);
    let v0 = params
        .get_value(&ph, others_id)
        .ok_or("no value for param 2")?;
    println!("[clapcheck] Others Level initial = {v0}");

    // ~6.4 s of paced processing
    let blocks = 1350usize;

    let mut captured: Vec<f32> = Vec::with_capacity(SR as usize * 12);
    let started = Instant::now();

    let mut input_audio_buffers = [[0.0f32; BLOCK]; 2];
    let mut output_audio_buffers = [[0.0f32; BLOCK]; 2];
    let mut input_ports = AudioPorts::with_capacity(2, 1);
    let mut output_ports = AudioPorts::with_capacity(2, 1);
    let mut input_events_buffer = EventBuffer::new();
    let mut output_events_buffer = EventBuffer::new();

    let any = || {
        Pckn::new(
            clack_host::events::Match::All,
            clack_host::events::Match::All,
            clack_host::events::Match::All,
            clack_host::events::Match::All,
        )
    };
    let click_id = ClapId::new(1);

    let mut phase = 0.0f64;
    let mut seek_off = 0.0f64;
    let mut audio = stopped.start_processing()?;

    for b in 0..blocks {
        // automation schedule (render rebuilds at grid edges, so effects
        // land between event-time and event-time + one interval):
        //   b=550 (~5.9s): Others Level -> 0
        //   b=850 (~9.1s): Others Level -> 1 AND Click Level -> 0
        input_events_buffer.clear();
        // Host transport: idle for the first ~1 s, then PLAYING at 120 BPM.
        // Simulated DAW seek at b=320 (~3.4 s): song position jumps to beat
        // 9.5 (mid-bar), so the plugin must re-anchor its grid to the next
        // bar line (beat 12) => interval boundary + click downbeats at
        // t ~= 4.67 + 2k seconds.
        if b == 320 {
            seek_off = 9.5 - (b as f64 * BLOCK as f64 / SR) * 2.0;
        }
        let beats = (b as f64 * BLOCK as f64 / SR) * 2.0 + seek_off;
        let mut tflags = TransportFlags::HAS_TEMPO
            | TransportFlags::HAS_BEATS_TIMELINE
            | TransportFlags::HAS_SECONDS_TIMELINE
            | TransportFlags::HAS_TIME_SIGNATURE;
        if b >= 100 {
            tflags |= TransportFlags::IS_PLAYING;
        }
        let tev = TransportEvent {
            header: EventHeader::new_core(0, EventFlags::empty()),
            flags: tflags,
            song_pos_beats: beats.into(),
            song_pos_seconds: (beats / 2.0).into(),
            tempo: 120.0,
            tempo_inc: 0.0,
            loop_start_beats: 0.0.into(),
            loop_end_beats: 0.0.into(),
            loop_start_seconds: 0.0.into(),
            loop_end_seconds: 0.0.into(),
            bar_start: ((beats / 4.0).floor() * 4.0).into(),
            bar_number: (beats / 4.0).floor() as i32,
            time_signature_numerator: 4,
            time_signature_denominator: 4,
        };
        input_events_buffer.push(&tev);
        if b == 550 {
            input_events_buffer.push(&ParamValueEvent::new(0, others_id, any(), 0.0));
        } else if b == 850 {
            input_events_buffer.push(&ParamValueEvent::new(0, others_id, any(), 1.0));
            input_events_buffer.push(&ParamValueEvent::new(0, click_id, any(), 0.0));
        }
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
                input_audio_buffers.iter_mut().map(InputChannel::constant),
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

    // restored value must be visible on the main thread afterwards
    let v1 = params.get_value(&ph, others_id).unwrap_or(-1.0);
    println!("[clapcheck] Others Level after automation = {v1}");

    instance.deactivate(audio);

    // ---- analysis: three windows around the automation schedule ----
    // render rebuilds at grid edges: an event at time e lands in (e, e+2s].
    // others only start rendering from the first FULL post-join interval
    // (live relay, no backfill): by ~4 s in. mute @5.9 -> landed by 7.9;
    // restore+clickoff @9.1 -> landed by 11.1.
    //   A [4.6,5.6]   click ON  + others ON
    //   B [8.3,9.0]   click ON  + others MUTED
    //   C [11.4,12.8] click OFF + others restored (bleed-free)
    let seg = |a: f64, b: f64| -> &[f32] {
        let i = (a * 10.0) as usize * SR as usize / 10;
        let j = (b * 10.0) as usize * SR as usize / 10;
        &captured[i..j]
    };
    let others_of =
        |s: &[f32]| goertzel(s, 440.0, SR) + goertzel(s, 330.0, SR) + goertzel(s, 220.0, SR);
    let click_of = |s: &[f32]| goertzel(s, 1000.0, SR) + goertzel(s, 1500.0, SR);

    let a = seg(4.6, 5.6);
    let b = seg(8.3, 9.0);
    let c = seg(11.4, 12.8);
    let (click_a, others_a) = (click_of(a), others_of(a));
    let (click_b, others_b) = (click_of(b), others_of(b));
    let (click_c, others_c) = (click_of(c), others_of(c));
    // loopback check in C: any 880 Hz (clapcheck's own input tone) is genuine
    // self-leak — but Opus coding of the 440 Hz sim tone adds 2nd-harmonic
    // distortion at 880 Hz, so only flag clearly-above-THD levels
    let self_leak = goertzel(c, 880.0, SR);
    let thd_ceiling = others_c * 0.02 + 1e-4;
    println!(
        "[clapcheck] A: click={click_a:.5} others={others_a:.5} | B(muted): click={click_b:.5} others={others_b:.5} | C(restored): click={click_c:.5} others={others_c:.5} | self880={self_leak:.5}"
    );

    let mut fail = 0;
    if click_a < 1e-4 || click_b < 1e-4 {
        println!("[clapcheck] FAIL: hub click missing in windows A/B");
        fail = 1;
    }
    if others_a < 1e-4 {
        println!("[clapcheck] FAIL: no other players' audio in window A");
        fail = 1;
    }
    if others_b > others_a * 0.5 {
        println!("[clapcheck] FAIL: Others Level=0 did not remove others' audio in window B");
        fail = 1;
    }
    if click_c > click_a * 0.1 {
        println!("[clapcheck] FAIL: Click Level=0 did not remove click in window C");
        fail = 1;
    }
    if others_c < 1e-4 {
        println!("[clapcheck] FAIL: Others Level restore did not bring others back in window C");
        fail = 1;
    }
    if (v1 - 1.0).abs() > f64::EPSILON {
        println!("[clapcheck] FAIL: restored param value not visible on main thread");
        fail = 1;
    }
    // host-tempo re-anchoring: after the seek at ~3.4 s (song pos -> beat 9.5),
    // the next grid boundary and every click downbeat (1500 Hz tick) must land
    // on the simulated bar lines at t ~= 4.67 + 2k s
    let db = |t: f64| goertzel(seg(t - 0.04, t + 0.12), 1500.0, SR);
    // bar-1 landing is SR-dependent: the seek sits at block 320 and the next
    // bar (beat 12) is 1.25 s of transport-time later
    let bar1 = 320.0 * BLOCK as f64 / SR + 1.25;
    if std::env::var("JJ_DEBUG").is_ok() {
        let mut t = bar1 - 0.7;
        while t < bar1 + 0.9 {
            println!(
                "[clapcheck] scan t={t:.2} 1500={:.5}",
                goertzel(seg(t, t + 0.1), 1500.0, SR)
            );
            t += 0.1;
        }
    }
    let db1 = db(bar1);
    let db2 = db(bar1 + 2.0);
    let db_off = goertzel(seg(bar1 + 0.63, bar1 + 0.79), 1500.0, SR);
    println!("[clapcheck] expect downbeat at t~{bar1:.2}");
    println!(
        "[clapcheck] downbeats: t{bar1:.2}={db1:.5} t{:.2}={db2:.5} (off-beat={db_off:.5})",
        bar1 + 2.0
    );
    if db1 < db_off * 3.0 || db2 < db_off * 3.0 {
        println!("[clapcheck] FAIL: click downbeat not aligned to host bar grid after seek");
        fail = 1;
    }
    if self_leak > thd_ceiling {
        println!("[clapcheck] WARN: input appearing in output (loopback risk)");
    }
    if fail == 0 {
        println!("[clapcheck] PASS");
    }
    std::process::exit(fail);
}
