# egui-video

Playback backends for video in egui.

## Language

**FFmpeg backend**:
The FFmpeg-based playback option, distinct from the native macOS backend. Neither name implies that one replaces the other.
_Avoid_: Legacy backend

**AVFoundation backend**:
The macOS system playback option, currently supported on Apple Silicon. It does not require FFmpeg or SDL2.
_Avoid_: Native backend when referring specifically to AVFoundation

**Metal import**:
The rendering path that lets wgpu on macOS sample AVFoundation video surfaces. It is not a playback backend.

**CPU textures**:
A rendering path that prepares decoded pictures on the CPU for egui. With AVFoundation, it uses the same system playback backend as Metal import.
_Avoid_: CPU backend
