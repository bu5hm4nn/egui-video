#[cfg(not(any(feature = "glow", feature = "wgpu")))]
compile_error!("Enable the `glow` or `wgpu` renderer feature for file-player");

#[cfg(any(feature = "glow", feature = "wgpu"))]
pub fn selected() -> eframe::Renderer {
    #[cfg(feature = "glow")]
    return eframe::Renderer::Glow;
    #[cfg(all(not(feature = "glow"), feature = "wgpu"))]
    return eframe::Renderer::Wgpu;
}
