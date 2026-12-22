//! jamjar core: grid clock, protocol types, stem writing, click generation.
//! No audio devices here — device I/O lives in the client shells.

pub mod clock;
pub mod clocksync;
pub mod codec;
pub mod frame;
pub mod proto;
pub mod stems;
pub mod click;

pub use clock::Grid;
