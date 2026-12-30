//! jamjar core: grid clock, protocol types, stem writing, click generation.
//! No audio devices here — device I/O lives in the client shells.

pub mod click;
pub mod clock;
pub mod clocksync;
pub mod codec;
pub mod frame;
pub mod gate;
pub mod names;
pub mod proto;
pub mod resample;
pub mod stems;
pub mod tape;
pub mod wav;

pub use clock::Grid;
