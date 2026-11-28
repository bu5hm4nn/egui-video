use std::ffi::OsString;

pub const HELP: &str = "\
Usage: file-player [OPTIONS] [VIDEO_PATH]

Without a path, open the interactive player. A path autoplays from the beginning.

  --video-texture cpu|glow-yuv  Video texture path (default: cpu).
                           glow-yuv requires --features glow-yuv; unsupported video can fall back to CPU.
  --video-size WIDTHxHEIGHT
                           Aspect-preserving video box in egui points, not physical pixels.
  --bench                  Measure media [5, 25) seconds and exit. Requires a local
                           VIDEO_PATH and --features diagnostics. Default box: 320x360.
  --bench-window START:END Override the benchmark media window in whole seconds.
  --feed-fixture           Open a scrollable feed of cached players from VIDEO_PATH bytes.
                           Requires --features feed-fixture (glow-yuv,feed-fixture for GPU).
                           Use a short clip: each cached player has its own temporary copy.
  -h, --help               Print this help.
  --                       Treat subsequent arguments as positional paths.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoTexture {
    #[default]
    Cpu,
    GlowYuv,
}

#[cfg(feature = "diagnostics")]
impl VideoTexture {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::GlowYuv => "gpu",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Player,
    Bench,
    Feed,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub video_texture: VideoTexture,
    pub video_size: Option<[u32; 2]>,
    pub mode: Mode,
    pub bench_window: Option<std::ops::Range<i64>>,
    pub path: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Run(Options),
}

impl Options {
    // Keep syntax parsing independent of the compiled features so both CLI paths can be tested.
    pub fn check_features(&self) -> Result<(), &'static str> {
        if self.video_texture == VideoTexture::GlowYuv && !cfg!(feature = "glow-yuv") {
            return Err(
                "--video-texture glow-yuv requires a file-player build with --features glow-yuv",
            );
        }
        if self.mode == Mode::Bench && !cfg!(feature = "diagnostics") {
            return Err("--bench requires a file-player build with --features diagnostics");
        }
        if self.mode == Mode::Feed && !cfg!(feature = "feed-fixture") {
            return Err("--feed-fixture requires a file-player build with --features feed-fixture");
        }
        Ok(())
    }
}

fn video_size(value: &str) -> Result<[u32; 2], &'static str> {
    const INVALID: &str = "--video-size expects positive integer WIDTHxHEIGHT in logical points";
    let (w, h) = value.split_once('x').ok_or(INVALID)?;
    let dimension = |s: &str| {
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(INVALID);
        }
        s.parse::<u32>().ok().filter(|&n| n > 0).ok_or(INVALID)
    };
    Ok([dimension(w)?, dimension(h)?])
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    let mut flags = true;
    let mut texture_set = false;
    while let Some(arg) = args.next() {
        let arg = arg
            .into_string()
            .map_err(|_| "Arguments, including VIDEO_PATH, must be valid UTF-8")?;
        if flags {
            match arg.as_str() {
                "--" => {
                    flags = false;
                    continue;
                }
                "-h" | "--help" => return Ok(Command::Help),
                flag if matches!(flag, "--renderer" | "--video-texture")
                    || flag.starts_with("--video-texture=") =>
                {
                    if texture_set {
                        return Err("the video texture path may only be set once".into());
                    }
                    let value = flag
                        .strip_prefix("--video-texture=")
                        .map(OsString::from)
                        .or_else(|| args.next());
                    options.video_texture = match (flag, value.as_deref().and_then(|s| s.to_str()))
                    {
                        (_, Some("cpu")) => VideoTexture::Cpu,
                        ("--renderer", Some("gpu")) => VideoTexture::GlowYuv,
                        (flag, Some("glow-yuv")) if flag != "--renderer" => VideoTexture::GlowYuv,
                        _ => return Err("--video-texture expects cpu or glow-yuv".into()),
                    };
                    texture_set = true;
                    continue;
                }
                "--video-size" => {
                    if options.video_size.is_some() {
                        return Err("--video-size may only be set once".into());
                    }
                    let value = args.next().ok_or("--video-size requires WIDTHxHEIGHT")?;
                    options.video_size = Some(video_size(
                        value.to_str().ok_or("--video-size requires WIDTHxHEIGHT")?,
                    )?);
                    continue;
                }
                "--bench-window" => {
                    if options.bench_window.is_some() {
                        return Err("--bench-window may only be set once".into());
                    }
                    const INVALID: &str =
                        "--bench-window expects START:END in whole seconds, with 0 <= START < END";
                    let value = args.next().ok_or(INVALID)?;
                    let (start, end) = value
                        .to_str()
                        .and_then(|s| s.split_once(':'))
                        .ok_or(INVALID)?;
                    let millis = |s: &str| s.parse::<i64>().ok().and_then(|s| s.checked_mul(1000));
                    let (start, end) = (millis(start).ok_or(INVALID)?, millis(end).ok_or(INVALID)?);
                    if start < 0 || start >= end {
                        return Err(INVALID.into());
                    }
                    options.bench_window = Some(start..end);
                    continue;
                }
                "--bench" | "--feed-fixture" => {
                    if options.mode != Mode::Player {
                        return Err("Choose only one of --bench or --feed-fixture".into());
                    }
                    options.mode = if arg == "--bench" {
                        Mode::Bench
                    } else {
                        Mode::Feed
                    };
                    continue;
                }
                _ if arg.starts_with('-') => return Err(format!("Unknown option: {arg}")),
                _ => {}
            }
        }
        if options.path.is_some() {
            return Err("Expected at most one VIDEO_PATH".into());
        }
        if arg.is_empty() {
            return Err("VIDEO_PATH may not be empty".into());
        }
        options.path = Some(arg);
    }
    if options.bench_window.is_some() && options.mode != Mode::Bench {
        return Err("--bench-window requires --bench".into());
    }
    if options.mode != Mode::Player && options.path.is_none() {
        return Err("--bench and --feed-fixture each require VIDEO_PATH".into());
    }
    Ok(Command::Run(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(OsString::from))
    }

    fn options(args: &[&str]) -> Options {
        let Command::Run(options) = parse_args(args).unwrap() else {
            panic!("expected Run");
        };
        options
    }

    #[test]
    fn interactive_defaults_and_positional_autoplay() {
        assert_eq!(options(&[]), Options::default());
        assert_eq!(
            options(&["my video.mp4"]).path.as_deref(),
            Some("my video.mp4")
        );
        assert_eq!(
            options(&["--", "-clip.mp4"]).path.as_deref(),
            Some("-clip.mp4")
        );
    }

    #[test]
    fn canonical_and_legacy_texture_flags_select_the_same_path() {
        assert_eq!(
            options(&["--video-texture", "glow-yuv"]),
            options(&["--renderer", "gpu"])
        );
        assert_eq!(
            options(&["--video-texture=cpu"]),
            options(&["--renderer", "cpu"])
        );
        assert!(parse_args(&["--video-texture=cpu", "--renderer", "gpu"]).is_err());
    }

    #[test]
    fn benchmark_and_feed_arguments() {
        assert_eq!(
            options(&[
                "--renderer",
                "gpu",
                "--video-size",
                "704x792",
                "--bench",
                "clip.mp4"
            ]),
            Options {
                video_texture: VideoTexture::GlowYuv,
                video_size: Some([704, 792]),
                mode: Mode::Bench,
                bench_window: None,
                path: Some("clip.mp4".into()),
            },
        );
        assert_eq!(options(&["clip.mp4", "--feed-fixture"]).mode, Mode::Feed);
        assert_eq!(
            options(&["--bench", "--bench-window", "5:13", "clip.mp4"]).bench_window,
            Some(5_000..13_000)
        );
    }

    #[test]
    fn help_does_not_require_compiled_features_or_a_path() {
        assert_eq!(
            parse_args(&["--renderer", "gpu", "--bench", "--help"]),
            Ok(Command::Help)
        );
        assert_eq!(parse_args(&["-h"]), Ok(Command::Help));
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        for args in [
            &["--bench"][..],
            &["--feed-fixture"],
            &["--bench", "--feed-fixture", "clip.mp4"],
            &["--bench-window", "5:13", "clip.mp4"],
            &["--bench", "--bench-window", "8:8", "clip.mp4"],
            &["--bogus"],
            &["--renderer"],
            &["--renderer", "wgpu"],
            &["--renderer", "cpu", "--renderer", "gpu"],
            &["--video-size"],
            &["one.mp4", "two.mp4"],
            &[""],
        ] {
            assert!(parse_args(args).is_err(), "accepted {args:?}");
        }
        for size in [
            "0x360",
            "320x0",
            "-1x2",
            "1.1x2",
            "320",
            "320X360",
            "320x360x2",
            "4294967296x1",
        ] {
            assert!(
                parse_args(&["--video-size", size]).is_err(),
                "accepted {size}"
            );
        }
    }

    #[test]
    fn optional_features_have_build_hints() {
        let gpu = options(&["--renderer", "gpu"]).check_features();
        let feed = options(&["--feed-fixture", "clip.mp4"]).check_features();
        let bench = options(&["--bench", "clip.mp4"]).check_features();
        assert_eq!(gpu.is_ok(), cfg!(feature = "glow-yuv"));
        assert_eq!(feed.is_ok(), cfg!(feature = "feed-fixture"));
        assert_eq!(bench.is_ok(), cfg!(feature = "diagnostics"));
        if let Err(hint) = bench {
            assert!(hint.contains("--features diagnostics"));
        }
        if let Err(hint) = gpu {
            assert!(hint.contains("--features glow-yuv"));
        }
        if let Err(hint) = feed {
            assert!(hint.contains("--features feed-fixture"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_non_utf8_path() {
        use std::os::unix::ffi::OsStringExt;
        assert!(parse([OsString::from_vec(vec![0xff])]).is_err());
    }
}
