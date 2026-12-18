//! DirectDraw / Direct3D emulation (filled in after the boot path works).

use crate::api::Registry;

#[derive(Default)]
pub struct DirectDraw {}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// guest address of 32-bit BGRX pixels
    pub pixels: u32,
    pub pitch: u32,
}

pub fn register(_r: &mut Registry) {}
