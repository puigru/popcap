//! emu: runs a 32-bit Windows program whose code is recompiled by x86jit.
//!
//! The crate is platform independent; the embedding (browser or Node, see the
//! "web" crate) implements [host::Host] to install generated wasm modules and
//! to provide time, graphics, audio and input.

pub mod api;
pub mod d3d;
pub mod dinput;
pub mod fasthash;
pub mod gfx;
pub mod gpu;
pub mod host;
pub mod mem;
pub mod native;
pub mod pe;
pub mod process;
pub mod sound;
pub mod thread;
pub mod vfs;

pub use process::{with, Emu};
