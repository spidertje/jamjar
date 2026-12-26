//! jamjar AU (v2 component) for GarageBand / Logic — the format wrapper only.
//!
//! All session logic (hub connection, interval grid, sample-rate bridge)
//! lives in `jamjar_clap::Session`, shared verbatim with the CLAP plugin, so
//! behavior is identical in both hosts. The audio grid is the HUB grid: like
//! the standalone client, this plugin free-runs against the hub clock and
//! ignores the host transport, so GarageBand tempo does not steer the jam
//! (play to jamjar's own click; session bpm is set when the session is made).
//!
//! Connection comes from the environment or `~/.jamjar/config.env`
//! (written by the `jamjar://` join handler), so musicians never open a
//! terminal: JAMJAR_URL / JAMJAR_TOKEN / JAMJAR_NAME.

use std::sync::Arc;

use jamjar_clap::{Config, PID_CLICK_LEVEL, PID_OTHERS_LEVEL, Session};
use manguebyte_core::AudioBuffer;
use manguebyte_dsp::{ProcessContext, ProcessSpec};
use manguebyte_params::{FloatParam, FloatRange, param_set};
use manguebyte_plugin::{AudioLayout, Plugin, PluginInfo, PluginKind};

pub struct JamJarAuParams {
    pub click_level: FloatParam,
    pub others_level: FloatParam,
}

param_set!(JamJarAuParams {
    click_level,
    others_level
});

pub struct JamJarAu {
    session: Arc<Session>,
    params: Arc<JamJarAuParams>,
    // sized in prepare(): the audio thread must not allocate
    mono_in: Vec<f32>,
    out: Vec<f32>,
}

impl Plugin for JamJarAu {
    const INFO: PluginInfo = PluginInfo {
        id: "com.jamjar.au",
        name: "jamjar",
        vendor: "jamjar",
        version: env!("CARGO_PKG_VERSION"),
        description: "Internet jam sessions: hear your bandmates, play to the shared click",
        kind: PluginKind::Effect,
    };
    const LAYOUT: AudioLayout = AudioLayout::STEREO_EFFECT;

    type Params = JamJarAuParams;

    fn new() -> Self {
        Self {
            session: Session::spawn(Arc::new(Config::from_env())),
            params: Arc::new(JamJarAuParams {
                click_level: FloatParam::new(
                    "click",
                    "Click Level",
                    FloatRange::linear(0.0, 1.0),
                    1.0,
                ),
                others_level: FloatParam::new(
                    "others",
                    "Others Level",
                    FloatRange::linear(0.0, 1.0),
                    1.0,
                ),
            }),
            mono_in: Vec::new(),
            out: Vec::new(),
        }
    }

    fn params(&self) -> Arc<JamJarAuParams> {
        Arc::clone(&self.params)
    }

    fn prepare(&mut self, spec: &ProcessSpec) {
        self.session.set_host_sr(spec.sample_rate);
        self.mono_in = vec![0.0; spec.max_block_size];
        self.out = vec![0.0; spec.max_block_size];
    }

    fn process(&mut self, buffer: &mut AudioBuffer<f32>, _ctx: &ProcessContext<'_, f32>) {
        // host automation lands before this block (AU SetParameter semantics)
        self.session
            .set_level(PID_CLICK_LEVEL, self.params.click_level.value() as f64);
        self.session
            .set_level(PID_OTHERS_LEVEL, self.params.others_level.value() as f64);

        let n = buffer.num_frames();
        if n == 0 {
            return;
        }
        let nch = buffer.num_channels().max(1);
        // down-mix to mono at the host rate
        for (i, m) in self.mono_in[..n].iter_mut().enumerate() {
            let mut acc = 0.0f32;
            for ch in buffer.iter_channels() {
                acc += ch[i];
            }
            *m = acc / nch as f32;
        }
        // shared audio core: mono host-rate in -> mono host-rate out
        self.out.resize(n, 0.0); // capacity fixed in prepare(): no allocation
        self.out[..n].fill(0.0);
        self.session
            .process_frames(&self.mono_in[..n], &mut self.out);
        // write the mono result back to every output channel
        for ch in buffer.iter_channels_mut() {
            ch[..n].copy_from_slice(&self.out[..n]);
        }
    }
}

impl Drop for JamJarAu {
    fn drop(&mut self) {
        self.session.request_shutdown();
    }
}

// The AU component entry point: on macOS this exports the AudioUnit factory;
// elsewhere it compiles inert so Linux CI can still check this crate.
manguebyte_au::export_au!(JamJarAu);
